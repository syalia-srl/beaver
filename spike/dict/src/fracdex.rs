use crate::{Error, Result};

const DIGITS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Find a binary-sorted base-62 key between two Beaver 2.5 keys.
pub(crate) fn between(lower: Option<&str>, upper: Option<&str>) -> Result<String> {
    let mut lower = lower.unwrap_or("");
    let mut upper = upper;
    if upper.is_some_and(|bound| lower >= bound)
        || lower
            .bytes()
            .chain(upper.unwrap_or("").bytes())
            .any(|byte| !DIGITS.contains(&byte))
    {
        return Err(Error::Invalid("invalid fractional list key bounds".into()));
    }

    let mut key = String::new();
    loop {
        let (first, rest) = first_digit(lower);
        let (ceiling, upper_rest) = upper.map(first_digit).unwrap_or((DIGITS.len(), ""));
        if upper == Some("") {
            return Err(Error::Invalid(
                "no fractional list key between bounds".into(),
            ));
        }
        if ceiling > first + 1 {
            key.push(char::from(DIGITS[(first + ceiling) / 2]));
            return Ok(key);
        }
        key.push(char::from(DIGITS[first]));
        if ceiling != first {
            // One digit below the upper bound. The suffix is unbounded above.
            upper = None;
        } else {
            upper = Some(upper_rest);
        }
        lower = rest;
    }
}

fn first_digit(key: &str) -> (usize, &str) {
    if key.is_empty() {
        return (0, "");
    }
    let digit = DIGITS.partition_point(|&digit| digit < key.as_bytes()[0]);
    (digit, &key[1..])
}

#[cfg(test)]
mod tests {
    use super::between;

    #[test]
    fn rejects_reversed_and_equal_bounds() {
        assert!(between(Some("W"), Some("V")).is_err());
        assert!(between(Some("V"), Some("V")).is_err());
    }
}
