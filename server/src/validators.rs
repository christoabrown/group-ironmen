use crate::error::ApiError;

/// Characters allowed in a group or member name.
fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_')
}

pub fn valid_name(name: &str) -> bool {
    (1..=16).contains(&name.len()) && name.chars().all(is_name_char) && !name.trim().is_empty()
}

pub enum ArrayFormat {
    Flat,
    ItemPairs,
}

pub fn validate_member_prop_length<T>(
    prop_name: &str,
    value: &Option<Vec<T>>,
    min: usize,
    max: usize,
    format: ArrayFormat,
) -> Result<(), ApiError> {
    let Some(x) = value else {
        return Ok(());
    };
    let len = x.len();
    if !(min..=max).contains(&len) {
        return Err(ApiError::GroupMemberValidationError(format!(
            "{} length violated range constraint {}..={} actual={}",
            prop_name, min, max, len
        )));
    }
    if matches!(format, ArrayFormat::ItemPairs) && len % 2 != 0 {
        return Err(ApiError::GroupMemberValidationError(format!(
            "{} must have an even number of elements (item-id/quantity pairs), got {}",
            prop_name, len
        )));
    }
    Ok(())
}

#[cfg(test)]
mod valid_name_tests {
    use super::*;

    #[test]
    fn valid_names() {
        let valid_names = [
            "test",
            "with space",
            "with 1234",
            "123",
            "with-dash",
            "dash-and space",
            "CAPITAL LETTERS",
            "MiXeD case-123",
            "0123456789",
            "underscore_name",
            " space",
            "space ",
        ];

        for name in valid_names {
            assert!(valid_name(name), "{} should have been a valid name", name);
        }
    }

    #[test]
    fn invalid_names() {
        let invalid_names = [
            "@SHARED",
            "invalid!",
            "@",
            "-=+[];'./,<>?\"\\|`~",
            "=",
            "+",
            "[",
            "]",
            ";",
            "'",
            ".",
            "/",
            ",",
            "<",
            ">",
            "?",
            "\"",
            "\\",
            "|",
            "`",
            "~",
            "",
            " ",
            "                 ",
        ];

        for name in invalid_names {
            assert!(
                !valid_name(name),
                "{} should have been an invalid name",
                name
            );
        }
    }

    /// The exact set of allowed characters, as the old `[^A-Za-z 0-9-_]`
    /// regex accepted it.
    #[test]
    fn allowed_characters() {
        let allowed: String = (0u8..=127)
            .map(char::from)
            .filter(|&c| valid_name(&format!("a{c}")))
            .collect();
        assert_eq!(
            allowed,
            " -0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_abcdefghijklmnopqrstuvwxyz"
        );
    }

    #[test]
    fn rejects_non_ascii_and_bad_lengths() {
        for name in ["é", "naïve", "名前", "a\u{0}", "abcdefghijklmnopq"] {
            assert!(
                !valid_name(name),
                "{name:?} should have been an invalid name"
            );
        }
        assert!(valid_name("abcdefghijklmnop"));
    }
}
