[CmdletBinding()]
param(
    [Parameter(Position = 0)]
    [string]$OutZip
)

$ErrorActionPreference = "Stop"

$ScriptDir = $PSScriptRoot
$RepoRoot = (Resolve-Path (Join-Path $ScriptDir "..")).Path
$OriginalRepoSource = Join-Path $RepoRoot "A2\original_repo"

if (-not (Test-Path (Join-Path $OriginalRepoSource "rwetac\Cargo.toml"))) {
    throw "Missing A2\original_repo. Run 'git submodule update --init' first."
}

if ([string]::IsNullOrWhiteSpace($OutZip)) {
    $OutZip = Join-Path $ScriptDir "A3_submission.zip"
} elseif (-not [System.IO.Path]::IsPathRooted($OutZip)) {
    $OutZip = [System.IO.Path]::GetFullPath((Join-Path (Get-Location) $OutZip))
}

$StageDir = Join-Path ([System.IO.Path]::GetTempPath()) ("a3_stage_" + [System.IO.Path]::GetRandomFileName())
New-Item -ItemType Directory -Path $StageDir -Force | Out-Null

try {
    # 1. Copy rwetac, architecture.md, Cargo.lock, and original_repo subset
    Copy-Item -Path (Join-Path $RepoRoot "rwetac") -Destination (Join-Path $StageDir "rwetac") -Recurse -Force
    Copy-Item -Path (Join-Path $RepoRoot "architecture.md") -Destination (Join-Path $StageDir "architecture.md") -Force
    Copy-Item -Path (Join-Path $RepoRoot "Cargo.lock") -Destination (Join-Path $StageDir "Cargo.lock") -Force

    $StageOriginalRepoDir = Join-Path $StageDir "original_repo"
    New-Item -ItemType Directory -Path $StageOriginalRepoDir -Force | Out-Null
    $OriginalRepoCargoToml = @"
[workspace]
members = [
    "rwetac"
]
resolver = "3"

[workspace.package]
license = "MIT"
"@
    [System.IO.File]::WriteAllText((Join-Path $StageOriginalRepoDir "Cargo.toml"), $OriginalRepoCargoToml, [System.Text.UTF8Encoding]::new($false))
    Copy-Item -Path (Join-Path $OriginalRepoSource "Cargo.lock") -Destination (Join-Path $StageOriginalRepoDir "Cargo.lock") -Force
    Copy-Item -Path (Join-Path $OriginalRepoSource "architecture.md") -Destination (Join-Path $StageOriginalRepoDir "architecture.md") -Force
    Copy-Item -Path (Join-Path $OriginalRepoSource "rwetac") -Destination (Join-Path $StageOriginalRepoDir "rwetac") -Recurse -Force

    # 2. Create root Cargo.toml with a3_cse as the root binary package
    $CargoToml = @"
[package]
name = "a3_cse"
version = "0.1.0"
edition = "2024"
license.workspace = true

[dependencies]
anyhow = "1.0.99"
wasmer = "6.0.1"

[workspace]
members = [
    "rwetac"
]
exclude = ["original_repo"]
resolver = "3"

[workspace.package]
license = "MIT"
"@

    [System.IO.File]::WriteAllText((Join-Path $StageDir "Cargo.toml"), $CargoToml, [System.Text.UTF8Encoding]::new($false))

    # 3. Copy A3/src/main.rs to top-level src/main.rs, A3/README.md to README.md, and A3/assignment_3.pdf
    $StageSrcDir = Join-Path $StageDir "src"
    New-Item -ItemType Directory -Path $StageSrcDir -Force | Out-Null
    Copy-Item -Path (Join-Path $ScriptDir "src\main.rs") -Destination (Join-Path $StageSrcDir "main.rs") -Force
    Copy-Item -Path (Join-Path $ScriptDir "README.md") -Destination (Join-Path $StageDir "README.md") -Force
    if (Test-Path (Join-Path $ScriptDir "assignment_3.pdf")) {
        Copy-Item -Path (Join-Path $ScriptDir "assignment_3.pdf") -Destination (Join-Path $StageDir "assignment_3.pdf") -Force
    }

    # Copy *.eta examples
    $StageExamplesDir = Join-Path $StageDir "examples"
    New-Item -ItemType Directory -Path $StageExamplesDir -Force | Out-Null

    Get-ChildItem -Path (Join-Path $ScriptDir "examples") -Filter "*.eta" | ForEach-Object {
        $destFile = Join-Path $StageExamplesDir $_.Name
        Copy-Item -Path $_.FullName -Destination $destFile -Force
    }

    # 4. Build the zip archive
    $OutZipDir = Split-Path -Path $OutZip -Parent
    if (-not [string]::IsNullOrEmpty($OutZipDir) -and -not (Test-Path $OutZipDir)) {
        New-Item -ItemType Directory -Path $OutZipDir -Force | Out-Null
    }
    if (Test-Path $OutZip) {
        Remove-Item -Path $OutZip -Force
    }

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [System.IO.Compression.ZipFile]::CreateFromDirectory(
        $StageDir,
        $OutZip,
        [System.IO.Compression.CompressionLevel]::Optimal,
        $false
    )

    Write-Host "Created zip archive at: $OutZip"
} finally {
    if (Test-Path $StageDir) {
        Remove-Item -Path $StageDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
