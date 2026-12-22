//! Server › Backup and the recovery sheet (RFC-012): what the pages
//! decide, kept apart from the pages so the host tests it.

use spoolframe_admin_api::backup::MIN_PASSWORD_CHARS;

/// Said before a password is typed, from a page reached over plain HTTP
/// from another machine (owner, 2026-12-08: allowed, with a warning).
pub const PLAIN_HTTP_BACKUP: &str = "This page is not encrypted. The password you type and the \
     backup file cross the network in the clear, where anyone on the way can read them. Use the \
     server's HTTPS address, or an SSH tunnel to http://localhost, if you can.";

/// The same warning, before the recovery sheet shows the phrase.
pub const PLAIN_HTTP_PHRASE: &str = "This page is not encrypted. The recovery phrase crosses \
     the network in the clear, where anyone on the way can read it. Use the server's HTTPS \
     address, or an SSH tunnel to http://localhost, if you can.";

/// Why the admin's own password, typed twice, will not do yet: `None`
/// when it will.
pub fn own_password_problem(first: &str, again: &str) -> Option<String> {
    let chars = first.chars().count();
    if chars < MIN_PASSWORD_CHARS {
        return Some(format!(
            "At least {MIN_PASSWORD_CHARS} characters ({chars} so far)."
        ));
    }
    if first != again {
        return Some("The two passwords differ.".into());
    }
    None
}

/// A backup's size, for its line: `1.4 MB`.
pub fn size_label(bytes: u64) -> String {
    const KB: f64 = 1000.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} bytes")
    } else if b < KB * KB {
        format!("{:.1} kB", b / KB)
    } else if b < KB * KB * KB {
        format!("{:.1} MB", b / (KB * KB))
    } else {
        format!("{:.1} GB", b / (KB * KB * KB))
    }
}

/// A backup's download, from its click to the admin saying they have the
/// file: the page says the download started only once the file came in
/// full, and counts the key saved only once the admin says they have it
/// (the browser may not have kept it). A click begins an attempt, it is
/// not the download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Download {
    /// Not begun, or begun again.
    Waiting,
    /// Asked for; the file has not come yet.
    Fetching,
    /// The whole file came, and the browser was given it to save.
    Started,
    /// The admin says they have the file: the key counts as saved.
    Kept,
    /// It did not come: why, and whether the same link may be tried
    /// again (else a new backup has to be made).
    Failed { why: String, again: bool },
}

impl Download {
    /// What a download that did not come, refused with `code` (`0`: never
    /// reached the server), leaves: a link used, past its time or
    /// another admin's (`NO_SUCH_LINK`) never works again; one cut off on
    /// the way may.
    pub fn failed(code: i32, why: String) -> Self {
        Self::Failed {
            why,
            again: code != spoolframe_admin_api::error_code::NO_SUCH_LINK,
        }
    }
}

/// How many times the page asks again for a backup whose call gave up
/// waiting (each waits a minute): the server makes it once and gives it
/// to the call again.
pub const BACKUP_WAITS: usize = 30;

/// The phrase's words in the sheet's rows, each with its number: four
/// columns of six, read down each column.
pub fn sheet_rows(words: &[String]) -> Vec<Vec<(usize, String)>> {
    const ROWS: usize = 6;
    (0..ROWS)
        .map(|row| {
            (0..words.len().div_ceil(ROWS))
                .filter_map(|col| {
                    let i = col * ROWS + row;
                    words.get(i).map(|w| (i + 1, w.clone()))
                })
                .collect()
        })
        .collect()
}

/// The banner's line while sealing waits for the key to be saved
/// (RFC-013).
pub const SEALING_WAITS: &str = "Until then, the server's secrets are not sealed to this machine.";

/// How the server's secrets are kept on disk (RFC-013), for the Server
/// page: what is in use, and a line under it.
pub fn sealing_line(sealing: spoolframe_admin_api::SecretSealing) -> (&'static str, &'static str) {
    use spoolframe_admin_api::SecretSealing as S;
    match sealing {
        S::Tpm2 => (
            "Sealed to the TPM",
            "A copied state directory or disk does not open elsewhere.",
        ),
        S::Host => (
            "Sealed to the host key",
            "A copied state directory does not open elsewhere; a whole disk does.",
        ),
        S::Systemd => (
            "Sealed by systemd",
            "The master key is given to the server by systemd.",
        ),
        S::Off => (
            "Not sealed",
            "The master key is a file beside the secrets, as secrets.sealing = off asks.",
        ),
        S::WaitingForKeySaved => (
            "Not sealed yet",
            "Sealed to this machine at the start after the server's key is saved.",
        ),
        S::NextStart => (
            "Sealed at the next start",
            "The master key is a file until then.",
        ),
        S::NoSystemd => (
            "Not sealed",
            "Without systemd the master key is a file beside the secrets: encrypt the disk.",
        ),
        _ => ("Unknown", ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_way_of_keeping_the_secrets_has_its_line() {
        use spoolframe_admin_api::SecretSealing as S;
        for sealing in [
            S::Tpm2,
            S::Host,
            S::Systemd,
            S::Off,
            S::WaitingForKeySaved,
            S::NextStart,
            S::NoSystemd,
        ] {
            let (said, line) = sealing_line(sealing);
            assert_ne!(said, "Unknown", "{sealing:?}");
            assert!(!line.is_empty(), "{sealing:?}");
        }
        assert_eq!(sealing_line(S::WaitingForKeySaved).0, "Not sealed yet");
    }

    #[test]
    fn an_own_password_needs_twelve_characters_typed_twice() {
        assert!(own_password_problem("short", "short").is_some());
        assert_eq!(
            own_password_problem("long enough pass", "long enough pasS"),
            Some("The two passwords differ.".into())
        );
        assert_eq!(
            own_password_problem("long enough pass", "long enough pass"),
            None
        );
    }

    /// A link the server no longer has cannot be tried again: only a new
    /// backup comes; a download cut off on the way may be.
    #[test]
    fn a_download_refused_as_no_such_link_asks_for_a_new_backup() {
        let gone = Download::failed(
            spoolframe_admin_api::error_code::NO_SUCH_LINK,
            "gone".into(),
        );
        assert_eq!(
            gone,
            Download::Failed {
                why: "gone".into(),
                again: false
            }
        );
        let cut = Download::failed(0, "cut off".into());
        assert!(matches!(cut, Download::Failed { again: true, .. }));
    }

    #[test]
    fn sizes_read_in_units() {
        assert_eq!(size_label(900), "900 bytes");
        assert_eq!(size_label(1_400_000), "1.4 MB");
    }

    #[test]
    fn the_sheet_reads_down_four_columns_of_six() {
        let words: Vec<String> = (1..=24).map(|n| format!("w{n}")).collect();
        let rows = sheet_rows(&words);
        assert_eq!(rows.len(), 6);
        assert_eq!(
            rows[0],
            [
                (1, "w1".into()),
                (7, "w7".into()),
                (13, "w13".into()),
                (19, "w19".into())
            ]
        );
        assert_eq!(rows[5][3], (24, "w24".into()));
    }
}
