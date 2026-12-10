use std::env;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use wasmer::{
    Function, FunctionEnv, FunctionEnvMut, Instance, Memory, Module, Store, Value, imports,
};

const DEFAULT_COL_WIDTH: usize = 58;
const MIN_COL_WIDTH: usize = 30;
const COLUMN_SEPARATOR: &str = " | ";

#[derive(Clone)]
struct AllocatorEnv {
    memory: Option<Memory>,
    heap_ptr: Arc<Mutex<u32>>,
}

fn eta_malloc(mut env: FunctionEnvMut<AllocatorEnv>, size: i32) -> i32 {
    let size = size.max(0) as u32;
    let align = 8u32;
    let heap_ptr = Arc::clone(&env.data().heap_ptr);
    let memory = env.data().memory.clone();

    let mut ptr_guard = heap_ptr.lock().unwrap();
    let curr = *ptr_guard;
    let aligned_curr = (curr + (align - 1)) & !(align - 1);
    let next_ptr = aligned_curr + size;

    if let Some(memory) = memory {
        let current_pages = memory.view(&env).size().0;
        let current_bytes = current_pages * 65536;
        if next_ptr > current_bytes {
            let needed_bytes = next_ptr - current_bytes;
            let pages_to_grow = needed_bytes.div_ceil(65536);
            if memory.grow(&mut env, pages_to_grow).is_err() {
                return 0;
            }
        }
    }

    *ptr_guard = next_ptr;
    aligned_curr as i32
}

fn run_wat_main(wat_path: &Path) -> Result<i64> {
    let wat_code = fs::read_to_string(wat_path)
        .with_context(|| format!("Failed to read WAT file {}", wat_path.display()))?;

    let mut store = Store::default();
    let module = Module::new(&store, &wat_code)
        .with_context(|| format!("Failed to compile WAT module {}", wat_path.display()))?;

    let heap_ptr = Arc::new(Mutex::new(0u32));
    let env = FunctionEnv::new(
        &mut store,
        AllocatorEnv {
            memory: None,
            heap_ptr,
        },
    );
    let eta_malloc_func = Function::new_typed_with_env(&mut store, &env, eta_malloc);

    let import_object = imports! {
        "env" => {
            "eta_malloc" => eta_malloc_func,
        }
    };

    let instance = Instance::new(&mut store, &module, &import_object)?;

    if let Ok(heap_base_global) = instance.exports.get_global("__heap_base")
        && let Some(heap_base) = heap_base_global.get(&mut store).i32()
        && let Ok(memory) = instance.exports.get_memory("memory")
    {
        let mut env_mut = env.into_mut(&mut store);
        env_mut.data_mut().memory = Some(memory.clone());
        *env_mut.data_mut().heap_ptr.lock().unwrap() = heap_base as u32;
    }

    let main_func = instance.exports.get_function("main")?;
    let results = main_func.call(&mut store, &[])?;
    match results.first() {
        Some(Value::I64(v)) => Ok(*v),
        Some(Value::I32(v)) => Ok(i64::from(*v)),
        other => bail!("Unexpected `main` return value: {other:?}"),
    }
}

/// Queries the current terminal width in columns, if stdout is a terminal
/// or `COLUMNS` is set in the environment.
fn detect_terminal_width() -> Option<usize> {
    if std::io::stdout().is_terminal()
        && let Some(cols) = platform_terminal_width()
    {
        return Some(cols);
    }

    env::var("COLUMNS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&c| c > 0)
}

#[cfg(windows)]
fn platform_terminal_width() -> Option<usize> {
    #[repr(C)]
    struct Coord {
        x: i16,
        y: i16,
    }

    #[repr(C)]
    struct SmallRect {
        left: i16,
        top: i16,
        right: i16,
        bottom: i16,
    }

    #[repr(C)]
    struct ConsoleScreenBufferInfo {
        size: Coord,
        cursor_position: Coord,
        attributes: u16,
        window: SmallRect,
        maximum_window_size: Coord,
    }

    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> isize;
        fn GetConsoleScreenBufferInfo(
            h_console_output: isize,
            lp_console_screen_buffer_info: *mut ConsoleScreenBufferInfo,
        ) -> i32;
    }

    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;

    unsafe {
        let handle = GetStdHandle(STD_OUTPUT_HANDLE);
        if handle == 0 || handle == -1 {
            return None;
        }
        let mut info = std::mem::zeroed::<ConsoleScreenBufferInfo>();
        if GetConsoleScreenBufferInfo(handle, &mut info) == 0 {
            return None;
        }
        let width = info.window.right - info.window.left + 1;
        if width > 0 {
            Some(width as usize)
        } else {
            None
        }
    }
}

#[cfg(unix)]
fn platform_terminal_width() -> Option<usize> {
    use std::process::Stdio;

    let tty = fs::File::open("/dev/tty").ok()?;
    let output = Command::new("stty")
        .arg("size")
        .stdin(Stdio::from(tty))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let cols = text.split_whitespace().nth(1)?.parse::<usize>().ok()?;
    (cols > 0).then_some(cols)
}

#[cfg(not(any(windows, unix)))]
fn platform_terminal_width() -> Option<usize> {
    None
}

fn column_width_for(term_width: Option<usize>) -> usize {
    match term_width {
        Some(w) => w
            .saturating_sub(COLUMN_SEPARATOR.len())
            .checked_div(2)
            .unwrap_or(DEFAULT_COL_WIDTH)
            .max(MIN_COL_WIDTH),
        None => DEFAULT_COL_WIDTH,
    }
}

fn visible_len(s: &str) -> usize {
    s.chars().count()
}

fn wrap_lines(text: &str, width: usize) -> Vec<String> {
    let mut wrapped = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r').replace('\t', "    ");
        if line.is_empty() {
            wrapped.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut current_len = 0usize;
        for ch in line.chars() {
            if current_len >= width {
                wrapped.push(current);
                current = String::new();
                current_len = 0;
            }
            current.push(ch);
            current_len += 1;
        }
        wrapped.push(current);
    }
    if wrapped.is_empty() {
        wrapped.push(String::new());
    }
    wrapped
}

fn print_side_by_side(title: &str, left: &str, right: &str, col_width: usize) {
    let sep = COLUMN_SEPARATOR;
    let total_width = col_width * 2 + sep.len();
    println!("{}", "=".repeat(total_width));
    println!("{title}");
    println!("{}", "=".repeat(total_width));
    println!(
        "{:<w$}{sep}{:<w$}",
        "BEFORE (class compiler)",
        "AFTER (Assignment 3: CSE)",
        w = col_width
    );
    println!("{}{sep}{}", "-".repeat(col_width), "-".repeat(col_width));

    let left_lines = wrap_lines(left, col_width);
    let right_lines = wrap_lines(right, col_width);
    let max_lines = left_lines.len().max(right_lines.len());

    for i in 0..max_lines {
        let l = left_lines.get(i).map(String::as_str).unwrap_or("");
        let r = right_lines.get(i).map(String::as_str).unwrap_or("");
        let l_pad = " ".repeat(col_width.saturating_sub(visible_len(l)));
        let r_pad = " ".repeat(col_width.saturating_sub(visible_len(r)));
        println!("{l}{l_pad}{sep}{r}{r_pad}");
    }
    println!();
}

/// Locates the `after` workspace manifest (packaged root or repo root).
fn find_after_manifest() -> Result<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let packaged = manifest_dir.join("Cargo.toml");
    if manifest_dir.join("rwetac").join("Cargo.toml").is_file() {
        return Ok(packaged);
    }
    if let Some(repo_root) = manifest_dir.parent() {
        let root_manifest = repo_root.join("Cargo.toml");
        if root_manifest.is_file() {
            return Ok(root_manifest);
        }
    }
    bail!("Could not locate workspace Cargo.toml for `rwetac`")
}

/// Locates the `examples/` directory (packaged root or `A3/examples`).
fn find_examples_dir() -> Result<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let candidates = [
        manifest_dir.join("examples"),
        PathBuf::from("examples"),
        PathBuf::from("A3").join("examples"),
    ];
    candidates
        .into_iter()
        .find(|p| p.is_dir())
        .context("Could not find `examples/` directory")
}

/// Locates the `original_repo` directory (packaged `original_repo` or `A2/original_repo`).
fn find_original_repo() -> Option<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut candidates = vec![
        manifest_dir.join("original_repo"),
        PathBuf::from("original_repo"),
        PathBuf::from("A2").join("original_repo"),
    ];
    if let Some(repo_root) = manifest_dir.parent() {
        candidates.push(repo_root.join("A2").join("original_repo"));
    }
    candidates.into_iter().find(|p| p.join("Cargo.toml").is_file())
}

fn try_init_original_repo_submodule() -> Result<PathBuf> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let Some(repo_root) = manifest_dir.parent() else {
        bail!("Could not find `original_repo` submodule. Run `git submodule update --init`.");
    };

    if !repo_root.join(".git").exists() || !repo_root.join(".gitmodules").is_file() {
        bail!("Could not find `original_repo` submodule. Run `git submodule update --init`.");
    }

    eprintln!("`A2/original_repo` is not initialized; running `git submodule update --init`...");
    let status = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["submodule", "update", "--init", "--", "A2/original_repo"])
        .status()
        .map_err(|e| {
            anyhow::anyhow!(
                "Failed to invoke `git` to initialize `A2/original_repo`: {e}. Run `git submodule update --init` manually."
            )
        })?;

    if !status.success() {
        bail!(
            "`git submodule update --init -- A2/original_repo` exited with {status}. Run `git submodule update --init` manually."
        );
    }

    find_original_repo()
        .context("Submodule initialized, but `original_repo/Cargo.toml` is still missing.")
}

fn build_compiler(manifest_path: &Path) -> Result<PathBuf> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let status = Command::new(&cargo)
        .arg("build")
        .arg("--quiet")
        .arg("--manifest-path")
        .arg(manifest_path)
        .arg("-p")
        .arg("rwetac")
        .status()
        .with_context(|| format!("Failed to invoke cargo for {}", manifest_path.display()))?;

    if !status.success() {
        bail!("cargo build failed for {}", manifest_path.display());
    }

    let target_dir = manifest_path
        .parent()
        .unwrap()
        .join("target")
        .join("debug");
    let exe_name = if cfg!(windows) {
        "rwetac.exe"
    } else {
        "rwetac"
    };
    let bin = target_dir.join(exe_name);
    if !bin.exists() {
        bail!("Built compiler binary not found at {}", bin.display());
    }
    Ok(bin)
}

struct CompileRun {
    count_output: String,
    opt_wtac: String,
    main_result: i64,
    facts_output: Option<String>,
}

fn run_compiler_on(
    bin: &Path,
    eta_src: &Path,
    work_dir: &Path,
    extra_args: &[&str],
    collect_facts: bool,
) -> Result<CompileRun> {
    fs::create_dir_all(work_dir)?;
    let file_name = eta_src
        .file_name()
        .context("Input file must have a file name")?;
    let stem = eta_src
        .file_stem()
        .and_then(|s| s.to_str())
        .context("Input file must have a UTF-8 stem")?;
    let copied = work_dir.join(file_name);
    let src_text = fs::read_to_string(eta_src)
        .with_context(|| format!("Failed to read {}", eta_src.display()))?;
    fs::write(&copied, src_text.replace("\r\n", "\n"))?;

    let mut cmd = Command::new(bin);
    cmd.arg(&copied).arg("--count").arg("--dump");
    cmd.args(extra_args);
    let output = cmd
        .output()
        .with_context(|| format!("Failed to run {}", bin.display()))?;

    if !output.status.success() {
        bail!(
            "{} failed on {}:\n{}",
            bin.display(),
            eta_src.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let count_output = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let opt_wtac_path = work_dir
        .join(format!("{stem}_debug"))
        .join(format!("{stem}_opt.debug.wtac"));
    let opt_wtac = fs::read_to_string(&opt_wtac_path)
        .with_context(|| format!("Failed to read {}", opt_wtac_path.display()))?;

    let wat_path = copied.with_extension("wat");
    let main_result = run_wat_main(&wat_path)?;

    let facts_output = if collect_facts {
        let facts_out = Command::new(bin)
            .arg(&copied)
            .arg("--facts")
            .arg("available")
            .output()
            .with_context(|| format!("Failed to run --facts available on {}", bin.display()))?;
        if !facts_out.status.success() {
            bail!(
                "{} --facts available failed:\n{}",
                bin.display(),
                String::from_utf8_lossy(&facts_out.stderr)
            );
        }
        Some(String::from_utf8_lossy(&facts_out.stdout).trim().to_string())
    } else {
        None
    };

    Ok(CompileRun {
        count_output,
        opt_wtac,
        main_result,
        facts_output,
    })
}

fn collect_eta_files(args: &[String], default_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let inputs: Vec<PathBuf> = if args.is_empty() {
        vec![default_dir.to_path_buf()]
    } else {
        args.iter().map(PathBuf::from).collect()
    };

    for path in inputs {
        if path.is_dir() {
            for entry in fs::read_dir(&path)? {
                let p = entry?.path();
                if p.extension().and_then(|e| e.to_str()) == Some("eta") {
                    files.push(p);
                }
            }
        } else if path.exists() {
            files.push(path);
        } else {
            bail!("Path does not exist: {}", path.display());
        }
    }

    files.sort();
    Ok(files)
}

fn format_column(run: &CompileRun) -> String {
    format!(
        "WASM main() = {}\n\n{}\n\n{}",
        run.main_result,
        run.count_output.trim(),
        run.opt_wtac.trim()
    )
}

fn compare_all(args: &[String]) -> Result<usize> {
    let examples_dir = find_examples_dir()?;
    let files = collect_eta_files(args, &examples_dir)?;
    if files.is_empty() {
        bail!("No .eta files found in {}", examples_dir.display());
    }

    let after_manifest = find_after_manifest()?;
    let after_bin = build_compiler(&after_manifest)?;

    let original_dir = match find_original_repo() {
        Some(dir) => dir,
        None => try_init_original_repo_submodule()?,
    };
    let before_bin = build_compiler(&original_dir.join("Cargo.toml"))?;

    let col_width = column_width_for(detect_terminal_width());
    let tmp_root = env::temp_dir().join("a3_cse_compare");
    if tmp_root.exists() {
        let _ = fs::remove_dir_all(&tmp_root);
    }
    fs::create_dir_all(&tmp_root)?;

    for (idx, eta_file) in files.iter().enumerate() {
        let before_dir = tmp_root.join(format!("case_{idx}_before"));
        let after_dir = tmp_root.join(format!("case_{idx}_after"));

        let before = run_compiler_on(&before_bin, eta_file, &before_dir, &["--opt"], false)?;
        let after = run_compiler_on(&after_bin, eta_file, &after_dir, &["--opt"], true)?;

        if before.main_result != after.main_result {
            bail!(
                "Semantic mismatch on {}: before={}, after={}",
                eta_file.display(),
                before.main_result,
                after.main_result
            );
        }

        let name = eta_file
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("<unknown>");
        print_side_by_side(
            name,
            &format_column(&before),
            &format_column(&after),
            col_width,
        );

        if let Some(facts) = &after.facts_output {
            let total_width = col_width * 2 + COLUMN_SEPARATOR.len();
            println!("{}", "-".repeat(total_width));
            println!("Available Expressions Analysis (--facts available) for {name}:");
            println!("{}", "-".repeat(total_width));
            println!("{facts}\n");
        }
    }

    let _ = fs::remove_dir_all(&tmp_root);
    Ok(files.len())
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match compare_all(&args) {
        Ok(count) => {
            println!(
                "Successfully compared {count} example(s); all before/after WASM outputs match."
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_examples_match_before_and_after_cse() {
        let count = compare_all(&[]).expect("comparison harness should succeed");
        assert!(count >= 3, "expected at least 3 examples in examples/");
    }
}
