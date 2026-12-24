//! An error printed with its causes, for logs.

use std::error::Error;
use std::fmt;

/// Prints an error followed by every [`Error::source`] below it, joined by
/// `": "`. A source whose text the output already ends with is left out: its
/// parent printed it.
///
/// For errors of our own files and databases. The source of a
/// [`crate::SyncError`] may name a remote address, which a log must not hold.
pub struct Chain<'a>(pub &'a dyn Error);

impl fmt::Display for Chain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut last = self.0.to_string();
        f.write_str(&last)?;
        let mut source = self.0.source();
        while let Some(s) = source {
            let text = s.to_string();
            if !last.ends_with(&text) {
                write!(f, ": {text}")?;
                last = text;
            }
            source = s.source();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StoreError;

    #[test]
    fn a_hidden_cause_is_printed_and_a_shown_one_is_not_repeated() {
        let full = || std::io::Error::from(std::io::ErrorKind::StorageFull);
        let io = StoreError::Io(full());
        assert_eq!(
            Chain(&io).to_string(),
            format!("store I/O error: {}", full())
        );

        #[derive(Debug, thiserror::Error)]
        #[error("closing: {0}")]
        struct Shows(#[source] StoreError);
        assert_eq!(
            Chain(&Shows(io)).to_string(),
            format!("closing: store I/O error: {}", full())
        );
    }
}
