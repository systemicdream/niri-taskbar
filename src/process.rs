use futures::AsyncReadExt;
use thiserror::Error;
use waybar_cffi::gtk::{
    gio::{File, prelude::InputStreamExtManual, traits::FileExt},
    glib::{self, Priority},
};

/// A running process.
pub struct Process {
    pub ppid: Option<i64>,
}

impl Process {
    /// Instantiates a new process.
    ///
    /// Under the hood, this parses `/proc/{pid}/stat` to get the parent PID,
    /// which is all we care about right now.
    #[tracing::instrument(level = "TRACE", err)]
    pub async fn new(pid: i64) -> Result<Self, Error> {
        // Implementation note: there are any number of crates that can do this,
        // but honestly, most of them are either buggy, introduce a new build
        // dependency, or way heavier than we need.
        //
        // Implementing this ourselves also has the benefit that we can use GIO,
        // which means that we integrate nicely with GLib's event loop for free.
        let stat = File::for_path(format!("/proc/{pid}/stat"));

        // The GIO InputStream interface is fairly byzantine, so we'll use the
        // provided extension trait to turn it into an `AsyncBufRead`, which is
        // much nicer to deal with.
        let mut stream = stat
            .read_future(Priority::DEFAULT)
            .await
            .map_err(|e| Error::Open { e, pid })?
            .into_async_buf_read(4096);

        // It's probably technically possible for the `comm` field to be invalid
        // UTF-8 and break this, but I don't think I care very much, honestly.
        let mut buffer = String::new();
        stream
            .read_to_string(&mut buffer)
            .await
            .map_err(|e| Error::Read { e, pid })?;

        Ok(Self {
            ppid: parse_ppid(&buffer, pid)?,
        })
    }
}

/// Parses the parent PID from the contents of `/proc/{pid}/stat`.
///
/// Per `proc_pid_stat(5)`, field 2 (`comm`) is wrapped in parentheses and can contain spaces or
/// parentheses itself, so we split after the final `')'` before reading field 3 (`state`) and
/// field 4 (`ppid`).
fn parse_ppid(stat: &str, pid: i64) -> Result<Option<i64>, Error> {
    let (_, after_comm) = stat
        .rsplit_once(") ")
        .ok_or(Error::InsufficientFields { pid })?;

    let ppid = after_comm
        .split(' ')
        .nth(1)
        .ok_or(Error::InsufficientFields { pid })?;

    let ppid = ppid.parse().map_err(|_| Error::ParentMalformedNumber {
        parent: ppid.to_owned(),
        pid,
    })?;

    // Convenience: PPID 0 indicates that the process is an orphan or PID 1.
    Ok(if ppid == 0 { None } else { Some(ppid) })
}

#[derive(Error, Debug)]
pub enum Error {
    #[error("malformed /proc/{pid}/stat: insufficient fields")]
    InsufficientFields { pid: i64 },

    #[error("parent PID not a valid number in /proc/{pid}/stat: {parent}")]
    ParentMalformedNumber { parent: String, pid: i64 },

    #[error("cannot open /proc/{pid}/stat for read: {e}")]
    Open {
        #[source]
        e: glib::Error,
        pid: i64,
    },

    #[error("error reading from /proc/{pid}/stat: {e}")]
    Read {
        #[source]
        e: futures::io::Error,
        pid: i64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_stat_line() {
        assert_eq!(parse_ppid("1234 (firefox) S 1000 1234", 1234).unwrap(), Some(1000));
    }

    #[test]
    fn parses_comm_with_spaces_and_parentheses() {
        assert_eq!(
            parse_ppid("42 (Web Content) S 99 42", 42).unwrap(),
            Some(99)
        );
        assert_eq!(
            parse_ppid("42 (Signal (Desktop)) S 99 42", 42).unwrap(),
            Some(99)
        );
    }

    #[test]
    fn ppid_zero_returns_none() {
        assert_eq!(parse_ppid("1 (systemd) S 0 1", 1).unwrap(), None);
    }

    #[test]
    fn rejects_malformed_stat_lines() {
        assert!(matches!(
            parse_ppid("1234 no-parens", 1234),
            Err(Error::InsufficientFields { pid: 1234 })
        ));
        assert!(matches!(
            parse_ppid("1234 (app) S", 1234),
            Err(Error::InsufficientFields { pid: 1234 })
        ));
        assert!(matches!(
            parse_ppid("1234 (app) S notanumber", 1234),
            Err(Error::ParentMalformedNumber { pid: 1234, .. })
        ));
    }
}
