// SPDX-License-Identifier: Apache-2.0

//! Names of machines and of their connectors, as mesher takes them.

/// The longest machine name.
pub const MACHINE_NAME_MAX_LEN: usize = 16;

/// The longest connector name.
pub const LOCAL_NAME_MAX_LEN: usize = 31;

/// Whether `name` is a lowercase letter, then lowercase letters, digits
/// and dashes, `max` characters at most.
fn fits(name: &str, max: usize) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && name.len() <= max
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn rule(what: &str, max: usize) -> String {
    format!(
        "a {what} name is a lowercase letter, then lowercase letters, digits and dashes, \
         {max} characters at most"
    )
}

/// Checks a connector name: `^[a-z][a-z0-9-]{0,30}$`.
///
/// # Errors
///
/// What a connector name must be.
pub fn check_local(name: &str) -> Result<(), String> {
    if fits(name, LOCAL_NAME_MAX_LEN) {
        Ok(())
    } else {
        Err(format!(
            "\"{name}\": {}",
            rule("connector", LOCAL_NAME_MAX_LEN)
        ))
    }
}

/// Checks a machine name: `^[a-z][a-z0-9-]{0,15}$`.
///
/// # Errors
///
/// What a machine name must be.
pub fn check_machine(name: &str) -> Result<(), String> {
    if fits(name, MACHINE_NAME_MAX_LEN) {
        Ok(())
    } else {
        Err(format!(
            "\"{name}\": {}",
            rule("machine", MACHINE_NAME_MAX_LEN)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_short_lowercase_words() {
        for good in ["files", "a", "git-2", "abcdefghijklmnopqrstuvwxyz01234"] {
            assert_eq!(check_local(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "Files",
            "2git",
            "-x",
            "a b",
            "a_b",
            "abcdefghijklmnopqrstuvwxyz012345",
        ] {
            assert!(check_local(bad).unwrap_err().contains("lowercase"), "{bad}");
        }
        assert_eq!(check_machine("laptop"), Ok(()));
        assert!(
            check_machine("a-very-long-machine")
                .unwrap_err()
                .contains("16")
        );
    }
}
