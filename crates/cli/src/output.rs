use std::io::Write;

use serde::Serialize;

/// Renders the CLI's top-level error line; the error chain may carry
/// server-provided text, so it is sanitized for the terminal (issue #1355).
pub(crate) fn render_error_for_terminal(err: &anyhow::Error) -> String {
    format!("Error: {}", terminal_safe_text(&format!("{err:#}")))
}

/// Returns true for Unicode format characters that can reorder or hide text
/// in bidi-aware terminals.
///
/// `char::is_control` covers only the Cc category, so U+202E (right-to-left
/// override) and the surrounding bidi controls can make a file name render
/// with a different extension than it actually has (issue #1356).
fn is_bidi_format_character(character: char) -> bool {
    matches!(
        character,
        '\u{061C}'                  // Arabic letter mark
            | '\u{200E}'            // left-to-right mark
            | '\u{200F}'            // right-to-left mark
            | '\u{202A}'..='\u{202E}' // embeddings and overrides
            | '\u{2066}'..='\u{2069}' // isolates
    )
}

fn is_terminal_unsafe(character: char) -> bool {
    character.is_control() || is_bidi_format_character(character)
}

/// Renders the `pwd` line; the directory comes from the server, so it is
/// escaped for the terminal (issues #1355, #1356).
pub(crate) fn format_pwd_output(directory: &str) -> String {
    terminal_safe_text(directory)
}

/// Makes server-provided text safe for line-oriented terminal output.
///
/// Control characters can change cursor position or emit terminal escape
/// sequences, and bidi format characters can reorder displayed text, so both
/// are rendered as visible Unicode escapes. This preserves normal UTF-8 paths
/// while keeping text output structurally stable.
pub(crate) fn terminal_safe_text(value: &str) -> String {
    if !value.chars().any(is_terminal_unsafe) {
        return value.to_string();
    }

    let mut sanitized = String::with_capacity(value.len());
    for character in value.chars() {
        if is_terminal_unsafe(character) {
            use std::fmt::Write;
            let _ = write!(sanitized, "\\u{{{:04x}}}", character as u32);
        } else {
            sanitized.push(character);
        }
    }
    sanitized
}

pub(crate) fn print_text_listing(entries: &[dockbridge_core::RemoteFile]) -> anyhow::Result<()> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_text_listing(&mut out, entries)
}

fn write_text_listing(
    out: &mut impl Write,
    entries: &[dockbridge_core::RemoteFile],
) -> anyhow::Result<()> {
    for entry in entries {
        let kind = if entry.is_directory { "dir" } else { "file" };
        propagate_listing_write(writeln!(
            out,
            "{kind}\t{}\t{}",
            entry.size,
            terminal_safe_text(&entry.path)
        ))?;
    }
    propagate_listing_write(out.flush())
}

pub(crate) fn print_json_listing(entries: Vec<dockbridge_core::RemoteFile>) -> anyhow::Result<()> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_json_listing(&mut out, &entries)
}

fn write_json_listing(
    out: &mut impl Write,
    entries: &[dockbridge_core::RemoteFile],
) -> anyhow::Result<()> {
    let json = json_listing(entries)?;
    propagate_listing_write(writeln!(out, "{json}").and_then(|_| out.flush()))
}

/// Propagates listing output errors while treating BrokenPipe as a quiet
/// early-consumer exit (issue #791).
fn propagate_listing_write(result: std::io::Result<()>) -> anyhow::Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Serializes a remote directory listing as a JSON array. Each entry's
/// `modified_at` is `null` when the server did not report a modification time.
fn json_listing(entries: &[dockbridge_core::RemoteFile]) -> anyhow::Result<String> {
    #[derive(Serialize)]
    struct JsonEntry<'a> {
        kind: &'a str,
        size: u64,
        path: &'a str,
        // `null` when no mtime is available — consumers must handle null.
        modified_at: Option<u64>,
    }

    let serde_entries: Vec<JsonEntry<'_>> = entries
        .iter()
        .map(|entry| JsonEntry {
            kind: if entry.is_directory { "dir" } else { "file" },
            size: entry.size,
            path: &entry.path,
            modified_at: entry.modified_at_secs,
        })
        .collect();
    serde_json::to_string(&serde_entries).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exit_codes::{exit_code_for_error, EXIT_OTHER};
    use dockbridge_core::{AppError, SftpError};

    #[test]
    fn terminal_safe_text_escapes_control_characters() {
        // Given: server-derived text containing terminal control sequences
        // When: rendering for the text output mode
        // Then: escape and line-structure control characters are visible
        assert_eq!(terminal_safe_text("/safe/path"), "/safe/path");
        assert_eq!(
            terminal_safe_text("\u{1b}[31m/path\u{a}\t"),
            "\\u{001b}[31m/path\\u{000a}\\u{0009}"
        );
    }

    #[test]
    fn terminal_safe_text_escapes_bidi_format_characters() {
        // Given: a file name that uses a right-to-left override to make
        // "txt.exe" render as "exe.txt"
        // When: rendering for text output
        // Then: the bidi controls are visible escapes, not display order
        assert_eq!(
            terminal_safe_text("invoice\u{202e}txt.exe"),
            "invoice\\u{202e}txt.exe"
        );

        for character in [
            '\u{061c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
            '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ] {
            let input = format!("a{character}b");
            let escaped = terminal_safe_text(&input);
            assert!(
                escaped.contains(&format!("\\u{{{:04x}}}", character as u32)),
                "expected U+{:04X} to be escaped, got {escaped}",
                character as u32
            );
        }

        // Ordinary format characters that do not reorder text stay intact.
        assert_eq!(terminal_safe_text("a\u{200d}b"), "a\u{200d}b");

        // Neighbours just outside each bidi range are not escaped.
        for character in [
            '\u{200b}', '\u{200c}', '\u{2029}', '\u{202f}', '\u{2065}', '\u{206a}',
        ] {
            let input = format!("a{character}b");
            assert_eq!(
                terminal_safe_text(&input),
                input,
                "U+{:04X}",
                character as u32
            );
        }
    }

    #[test]
    fn pwd_output_escapes_bidi_override() {
        // Given: a server-provided directory with a right-to-left override
        // When: rendering the pwd line
        // Then: the override is a visible escape
        assert_eq!(
            format_pwd_output("/home/invoice\u{202e}txt.exe"),
            "/home/invoice\\u{202e}txt.exe"
        );
    }

    #[test]
    fn error_chain_output_is_terminal_safe() {
        // Given: a server-derived error message carrying an ANSI escape
        // When: formatting the error chain for stderr
        // Then: the escape is visible text, not a terminal control sequence
        let err = anyhow::Error::new(AppError::Sftp(SftpError::ListFailed {
            path: "/tmp".to_string(),
            message: "denied\u{1b}[2Jby server".to_string(),
        }));
        let rendered = render_error_for_terminal(&err);
        assert!(rendered.starts_with("Error: "), "got {rendered}");
        assert!(rendered.contains("\\u{001b}"), "got {rendered}");
        assert!(!rendered.contains('\u{1b}'), "got {rendered}");
    }

    fn remote_file(path: &str, is_directory: bool, size: u64) -> dockbridge_core::RemoteFile {
        dockbridge_core::RemoteFile {
            name: path.rsplit('/').next().unwrap_or(path).to_string(),
            path: path.to_string(),
            is_directory,
            is_symlink: false,
            size,
            modified_at_secs: None,
            permissions: None,
            uid: None,
            gid: None,
            symlink_target: None,
            symlink_target_is_dir: None,
        }
    }

    #[test]
    fn text_listing_formats_entries_and_escapes_paths() {
        let entries = vec![
            remote_file("/upload/a.txt", false, 12),
            remote_file("/upload/invoice\u{202e}txt.exe", true, 0),
        ];
        let mut out = ListingWriter::default();
        write_text_listing(&mut out, &entries).expect("write text listing");
        assert_eq!(
            out.bytes.as_slice(),
            b"file\t12\t/upload/a.txt\ndir\t0\t/upload/invoice\\u{202e}txt.exe\n"
        );
        assert!(out.flush_called);
    }

    #[derive(Default)]
    struct ListingWriter {
        bytes: Vec<u8>,
        fail_write_after: Option<(usize, std::io::ErrorKind)>,
        flush_error: Option<std::io::ErrorKind>,
        flush_called: bool,
    }

    impl Write for ListingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let len = if let Some((limit, kind)) = self.fail_write_after {
                if self.bytes.len() >= limit {
                    return Err(kind.into());
                }
                buf.len().min(limit - self.bytes.len())
            } else {
                buf.len()
            };
            self.bytes.extend_from_slice(&buf[..len]);
            Ok(len)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.flush_called = true;
            match self.flush_error {
                Some(kind) => Err(kind.into()),
                None => Ok(()),
            }
        }
    }

    #[test]
    fn json_listing_writes_and_flushes_empty_array() {
        let mut out = ListingWriter::default();
        write_json_listing(&mut out, &[]).expect("write empty listing");
        assert_eq!(out.bytes.as_slice(), b"[]\n");
        assert!(out.flush_called);
    }

    #[test]
    fn json_listing_propagates_write_errors_even_after_partial_output() {
        use std::io::ErrorKind;

        for kind in [
            ErrorKind::StorageFull,
            ErrorKind::QuotaExceeded,
            ErrorKind::Other,
        ] {
            for limit in [0, 1] {
                let mut out = ListingWriter {
                    fail_write_after: Some((limit, kind)),
                    ..Default::default()
                };
                let err = write_json_listing(&mut out, &[]).expect_err("write must fail");
                assert_eq!(err.downcast_ref::<std::io::Error>().unwrap().kind(), kind);
                assert_eq!(exit_code_for_error(&err), EXIT_OTHER);
                assert_eq!(out.bytes.as_slice(), &b"[]\n"[..limit]);
                assert!(!out.flush_called);
            }
        }
    }

    #[test]
    fn json_listing_propagates_flush_errors() {
        use std::io::ErrorKind;

        for kind in [
            ErrorKind::StorageFull,
            ErrorKind::QuotaExceeded,
            ErrorKind::Other,
        ] {
            let mut out = ListingWriter {
                flush_error: Some(kind),
                ..Default::default()
            };
            let err = write_json_listing(&mut out, &[]).expect_err("flush must fail");
            assert_eq!(err.downcast_ref::<std::io::Error>().unwrap().kind(), kind);
            assert_eq!(exit_code_for_error(&err), EXIT_OTHER);
            assert_eq!(out.bytes.as_slice(), b"[]\n");
            assert!(out.flush_called);
        }
    }

    #[test]
    fn json_listing_ignores_only_broken_pipe_on_write_or_flush() {
        for limit in [0, 1] {
            let mut out = ListingWriter {
                fail_write_after: Some((limit, std::io::ErrorKind::BrokenPipe)),
                ..Default::default()
            };
            write_json_listing(&mut out, &[]).expect("broken pipe must exit quietly");
            assert_eq!(out.bytes.as_slice(), &b"[]\n"[..limit]);
            assert!(!out.flush_called);
        }

        let mut out = ListingWriter {
            flush_error: Some(std::io::ErrorKind::BrokenPipe),
            ..Default::default()
        };
        write_json_listing(&mut out, &[]).expect("broken pipe on flush must exit quietly");
        assert_eq!(out.bytes.as_slice(), b"[]\n");
        assert!(out.flush_called);
    }

    #[test]
    fn json_listing_serializes_entries_with_expected_keys() {
        use dockbridge_core::RemoteFile;
        use serde_json::Value;

        let entries = vec![
            RemoteFile {
                name: "a.txt".to_string(),
                path: "/upload/a.txt".to_string(),
                is_directory: false,
                is_symlink: false,
                size: 12,
                modified_at_secs: Some(1_700_000_000),
                permissions: Some(0o644),
                uid: Some(501),
                gid: Some(20),
                symlink_target: None,
                symlink_target_is_dir: None,
            },
            RemoteFile {
                name: "dir".to_string(),
                path: "/upload/dir".to_string(),
                is_directory: true,
                is_symlink: false,
                size: 0,
                modified_at_secs: None,
                permissions: Some(0o755),
                uid: Some(501),
                gid: Some(20),
                symlink_target: None,
                symlink_target_is_dir: None,
            },
        ];

        let json_text = json_listing(&entries).expect("serialize listing");
        let mut out = ListingWriter::default();
        write_json_listing(&mut out, &entries).expect("write listing");
        assert_eq!(out.bytes.as_slice(), format!("{json_text}\n").as_bytes());
        assert!(out.flush_called);
        let json: Value = serde_json::from_str(&json_text).expect("valid JSON");
        let array = json.as_array().expect("array");
        assert_eq!(array.len(), 2);
        assert_eq!(array[0]["kind"], "file");
        assert_eq!(array[0]["size"], 12);
        assert_eq!(array[0]["path"], "/upload/a.txt");
        assert_eq!(array[0]["modified_at"], 1_700_000_000);
        assert_eq!(array[1]["kind"], "dir");
        assert_eq!(array[1]["modified_at"], serde_json::Value::Null);
    }
}
