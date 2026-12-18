//! Read selectors for VFS-backed files.
//!
//! A selector describes which part of a text file a read operation should
//! return. See `parse_selector` for the accepted syntax.

use thiserror::Error;

/// Describes a selection over the lines of a text file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selector {
    /// Return the whole file unchanged.
    Raw,
    /// Return a (possibly open-ended) range of 1-based lines.
    Lines {
        start: Option<usize>,
        end: Option<usize>,
    },
    /// Return the last `n` lines.
    Tail { n: usize },
    /// Return nothing.
    None,
}

/// Error returned when a selector string cannot be parsed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SelectorError {
    #[error("invalid selector: {0}")]
    Invalid(String),
}

/// Backwards-compatible alias.
pub type ParseSelectorError = SelectorError;

/// Parse a selector string.
///
/// Accepted forms:
/// - `raw` — the entire file
/// - `1-50` — lines 1 through 50 (inclusive)
/// - `10-` — lines 10 to end of file
/// - `-20` — first 20 lines
/// - `42` — line 42 only
/// - `tail:50` — last 50 lines
/// - empty / `none` — no content
pub fn parse_selector(s: &str) -> Result<Selector, SelectorError> {
    let input = s.trim();
    if input.is_empty() {
        return Ok(Selector::None);
    }
    let lower = input.to_ascii_lowercase();
    if lower == "raw" {
        return Ok(Selector::Raw);
    }
    if lower == "none" || lower == "nil" || lower == "null" {
        return Ok(Selector::None);
    }
    if let Some(rest) = lower.strip_prefix("tail:") {
        let rest = rest.trim();
        let n: usize = rest
            .parse()
            .map_err(|_| SelectorError::Invalid(input.to_string()))?;
        if n == 0 {
            return Err(SelectorError::Invalid(input.to_string()));
        }
        return Ok(Selector::Tail { n });
    }
    if input.contains('-') {
        let (left, right) = input.split_once('-').unwrap();
        let left = left.trim();
        let right = right.trim();
        let start = if left.is_empty() {
            None
        } else {
            let value: usize = left
                .parse()
                .map_err(|_| SelectorError::Invalid(input.to_string()))?;
            if value == 0 {
                return Err(SelectorError::Invalid(input.to_string()));
            }
            Some(value)
        };
        let end = if right.is_empty() {
            None
        } else {
            let value: usize = right
                .parse()
                .map_err(|_| SelectorError::Invalid(input.to_string()))?;
            if value == 0 {
                return Err(SelectorError::Invalid(input.to_string()));
            }
            Some(value)
        };
        if start.is_none() && end.is_none() {
            return Err(SelectorError::Invalid(input.to_string()));
        }
        if let (Some(s), Some(e)) = (start, end) {
            if s > e {
                return Err(SelectorError::Invalid(input.to_string()));
            }
        }
        return Ok(Selector::Lines { start, end });
    }
    let value: usize = input
        .parse()
        .map_err(|_| SelectorError::Invalid(input.to_string()))?;
    if value == 0 {
        return Err(SelectorError::Invalid(input.to_string()));
    }
    Ok(Selector::Lines {
        start: Some(value),
        end: Some(value),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw() {
        assert_eq!(parse_selector("raw").unwrap(), Selector::Raw);
        assert_eq!(parse_selector("  RAW  ").unwrap(), Selector::Raw);
    }

    #[test]
    fn none() {
        assert_eq!(parse_selector("").unwrap(), Selector::None);
        assert_eq!(parse_selector("none").unwrap(), Selector::None);
    }

    #[test]
    fn range() {
        assert_eq!(
            parse_selector("1-50").unwrap(),
            Selector::Lines {
                start: Some(1),
                end: Some(50)
            }
        );
    }

    #[test]
    fn open_end() {
        assert_eq!(
            parse_selector("10-").unwrap(),
            Selector::Lines {
                start: Some(10),
                end: None
            }
        );
    }

    #[test]
    fn open_start() {
        assert_eq!(
            parse_selector("-20").unwrap(),
            Selector::Lines {
                start: None,
                end: Some(20)
            }
        );
    }

    #[test]
    fn tail() {
        assert_eq!(parse_selector("tail:50").unwrap(), Selector::Tail { n: 50 });
        assert_eq!(parse_selector("tail: 5").unwrap(), Selector::Tail { n: 5 });
    }

    #[test]
    fn single_line() {
        assert_eq!(
            parse_selector("7").unwrap(),
            Selector::Lines {
                start: Some(7),
                end: Some(7)
            }
        );
    }

    #[test]
    fn invalid() {
        assert!(parse_selector("abc").is_err());
        assert!(parse_selector("1-0").is_err());
        assert!(parse_selector("5-3").is_err());
        assert!(parse_selector("tail:0").is_err());
        assert!(parse_selector("tail:x").is_err());
    }
}
