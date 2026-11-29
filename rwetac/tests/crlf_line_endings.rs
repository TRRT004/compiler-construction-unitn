// Regression tests for CRLF line endings in the lexer.
//
// Previously, `Token::Newline` only matched `\n+`, so `\r` produced a
// `LexicalError` which `Lexer::next` converted into `None` (EOF), silently
// truncating CRLF inputs at the first blank `\r\n` line.

use rwetac::{lexer, parser, resolver, typecheck};

fn validate(src: &str) -> Result<(), String> {
    let mut p = parser::Parser::new(lexer::Lexer::new(src));
    let mut ast = p.parse_program().map_err(|e| format!("parse: {e}"))?;
    resolver::Resolver::new()
        .resolve(&mut ast)
        .map_err(|e| format!("resolve: {}", e.msg))?;
    typecheck::Typechecker::new()
        .typecheck(&ast)
        .map_err(|e| format!("typecheck: {e:?}"))
}

#[test]
fn crlf_with_blank_line_does_not_hide_semantic_error() {
    let src = concat!(
        "// Header comment\r\n",
        "\r\n",
        "main() : int {\r\n",
        "    x : int = true\r\n",
        "    return x\r\n",
        "}\r\n",
    );
    let err = validate(src).expect_err("type error after CRLF blank line must not be swallowed");
    assert!(
        err.starts_with("typecheck:"),
        "expected typecheck error, got: {err}"
    );
}

#[test]
fn crlf_with_blank_line_does_not_hide_parse_error() {
    let src = concat!(
        "// Header comment\r\n",
        "\r\n",
        "broken(a : int, : bool) : int {\r\n",
        "    return a\r\n",
        "}\r\n",
    );
    let err = validate(src).expect_err("parse error after CRLF blank line must not be swallowed");
    assert!(err.starts_with("parse:"), "expected parse error, got: {err}");
}

#[test]
fn crlf_valid_program_parses_and_validates() {
    let src = concat!(
        "// Valid CRLF program\r\n",
        "\r\n",
        "main() : int {\r\n",
        "    x : int = 40\r\n",
        "    return x + 2\r\n",
        "}\r\n",
    );
    assert_eq!(validate(src), Ok(()));
    let mut p = parser::Parser::new(lexer::Lexer::new(src));
    let ast = p.parse_program().expect("valid CRLF program should parse");
    assert_eq!(ast.decls.len(), 1);
}
