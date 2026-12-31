//! # Metric value reference
//!
//! Generate the README's "Metric Value Reference" tables from the state enums
//! they document: the systemd system state, the per-unit active/load states
//! and the networkd interface states.
//!
//! The tables mirror that README section, so enums documented elsewhere are not
//! included: networkd's `OnlineState` is not part of monitord's stats and the
//! security predicate is documented under "Security exposure scores".
//!
//! The generated block lives between [`START_MARKER`] and [`END_MARKER`] in
//! `README.md`. `cargo test` checks the checked-in block still matches the
//! enums; refresh it with:
//!
//! ```text
//! cargo run --example metric_value_reference -- --update
//! ```

use strum::IntoEnumIterator;

use crate::networkd::AddressState;
use crate::networkd::AdminState;
use crate::networkd::BoolState;
use crate::networkd::CarrierState;
use crate::networkd::OperState;
use crate::system::SystemdSystemState;
use crate::unit_constants::SystemdUnitActiveState;
use crate::unit_constants::SystemdUnitLoadState;

/// Marks the start of the generated Metric Value Reference block in README.md.
pub const START_MARKER: &str = "<!-- metric-value-reference:start -->";
/// Marks the end of the generated Metric Value Reference block in README.md.
pub const END_MARKER: &str = "<!-- metric-value-reference:end -->";

/// A rendered table: its Markdown heading and `(integer value, state name)` rows.
struct Table {
    heading: &'static str,
    rows: Vec<(u8, String)>,
}

/// Build the rows for `E` from every variant, sorted by integer value.
///
/// The enums are `#[repr(u8)]` state enums that derive `IntEnum` (giving
/// `From<E> for u8`) and `EnumIter`. `label` maps a variant to the state name
/// shown in the README: usually its `Display`, but a few enums deliberately
/// display their Rust spelling (`not_found`, `False`, `no_carrier`) while
/// systemd and the reference tables use `not-found`, `false`, `no-carrier`.
fn table<E>(heading: &'static str, label: impl Fn(&E) -> String) -> Table
where
    E: IntoEnumIterator + Into<u8>,
{
    let mut rows: Vec<(u8, String)> = E::iter()
        .map(|state| {
            let state_name = label(&state);
            (state.into(), state_name)
        })
        .collect();
    rows.sort_unstable_by_key(|(value, _)| *value);
    Table { heading, rows }
}

/// Render the generated block between the markers (without the markers themselves).
///
/// Tables are ordered as in README.md: system state, unit states, then the
/// networkd interface states. Rows are ordered by integer value.
pub fn render() -> String {
    let tables = [
        table::<SystemdSystemState>("**system-state**", |state| state.to_string()),
        table::<SystemdUnitActiveState>(
            "**active_state** (unit_states.\\*.active_state)",
            |state| state.to_string(),
        ),
        table::<SystemdUnitLoadState>("**load_state** (unit_states.\\*.load_state)", |state| {
            match state {
                SystemdUnitLoadState::not_found => "not-found".to_string(),
                other => other.to_string(),
            }
        }),
        table::<AddressState>(
            "**networkd address_state / ipv4_address_state / ipv6_address_state**",
            |state| state.to_string(),
        ),
        table::<AdminState>("**networkd admin_state**", |state| state.to_string()),
        table::<CarrierState>("**networkd carrier_state**", |state| match state {
            CarrierState::no_carrier => "no-carrier".to_string(),
            CarrierState::degraded_carrier => "degraded-carrier".to_string(),
            other => other.to_string(),
        }),
        table::<OperState>("**networkd oper_state**", |state| match state {
            OperState::no_carrier => "no-carrier".to_string(),
            OperState::degraded_carrier => "degraded-carrier".to_string(),
            other => other.to_string(),
        }),
        table::<BoolState>("**networkd required_for_online**", |state| match state {
            BoolState::False => "false".to_string(),
            BoolState::True => "true".to_string(),
            other => other.to_string(),
        }),
    ];

    let mut rendered = String::new();
    for Table { heading, rows } in tables {
        rendered.push_str(heading);
        rendered.push_str("\n\n| Value | State |\n|-------|-------|\n");
        for (value, state) in rows {
            rendered.push_str(&format!("| {value} | {state} |\n"));
        }
        rendered.push('\n');
    }
    rendered.push_str(BOOL_STATE_NOTE);
    rendered
}

/// `BoolState` needs a note because its `unknown` sentinel is `u8::MAX`, not `0`.
const BOOL_STATE_NOTE: &str =
    "Note the `unknown` sentinel is `255` (`u8::MAX`), not `0` — `0` means an\n\
explicit `false`. Alerting rules should treat `255` as \"no data\", not as\n\
\"not required for online\".";

/// Return the block currently between the markers in `readme`.
///
/// Returns `None` when either marker is missing. CRLF is normalised to LF so
/// the check works on Windows checkouts too.
pub fn extract(readme: &str) -> Option<String> {
    let (_, after_start) = readme.split_once(START_MARKER)?;
    let (block, _) = after_start.split_once(END_MARKER)?;
    Some(block.replace("\r\n", "\n").trim_matches('\n').to_string())
}

/// Replace the block between the markers in `readme` with `generated`.
///
/// Returns `None` if either marker is missing. Everything outside the markers
/// is preserved, and the README's newline style is kept.
pub fn replace(readme: &str, generated: &str) -> Option<String> {
    let (before, after_start) = readme.split_once(START_MARKER)?;
    let (_, after_end) = after_start.split_once(END_MARKER)?;
    let newline = if readme.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let body = generated
        .trim_end_matches(['\r', '\n'])
        .replace('\n', newline);
    Some(format!(
        "{before}{START_MARKER}{newline}{body}{newline}{END_MARKER}{after_end}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    const README: &str = include_str!("../README.md");

    #[test]
    fn readme_metric_value_reference_is_current() {
        let generated = render();
        assert_eq!(
            extract(README).as_deref(),
            Some(generated.as_str()),
            "README.md Metric Value Reference is stale; run: \
             cargo run --example metric_value_reference -- --update"
        );
    }

    #[test]
    fn state_names_and_values_are_canonical() {
        let rendered = render();
        assert!(rendered.contains("| 3 | routable |"));
        assert!(rendered.contains("| 2 | no-carrier |"));
        assert!(rendered.contains("| 4 | degraded-carrier |"));
        assert!(rendered.contains("| 3 | no-carrier |"));
        assert!(rendered.contains("| 5 | degraded-carrier |"));
        assert!(rendered.contains("| 4 | not-found |"));
        // The underscore spelling is what the D-Bus and varlink parsers pass
        // after normalising hyphens, so it must still parse.
        assert_eq!(
            SystemdUnitLoadState::from_str("not_found"),
            Ok(SystemdUnitLoadState::not_found)
        );
        assert!(rendered.contains(
            "**networkd required_for_online**\n\n| Value | State |\n|-------|-------|\n\
             | 0 | false |\n| 1 | true |\n| 255 | unknown |\n"
        ));
    }

    #[test]
    fn replace_rewrites_only_the_marked_block() {
        let original = "before\r\n<!-- metric-value-reference:start -->\r\nold\r\n\
                        <!-- metric-value-reference:end -->\r\nafter\r\n";
        let updated = replace(original, "new\ncontent").expect("markers present");
        assert_eq!(
            updated,
            "before\r\n<!-- metric-value-reference:start -->\r\nnew\r\ncontent\r\n\
             <!-- metric-value-reference:end -->\r\nafter\r\n"
        );
        assert_eq!(extract(&updated).as_deref(), Some("new\ncontent"));
        assert_eq!(
            replace(&updated, "new\ncontent").as_deref(),
            Some(updated.as_str())
        );
    }

    #[test]
    fn missing_markers_are_reported() {
        assert_eq!(extract("no markers here"), None);
        assert_eq!(replace("no markers here", "generated"), None);
        assert_eq!(extract(START_MARKER), None);
    }
}
