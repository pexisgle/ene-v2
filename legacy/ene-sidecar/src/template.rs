//! `${name}` in what a program is started with, filled in once its value is known.

use std::collections::BTreeMap;

/// The names `text` leaves open, in their order.
pub fn names(text: &str) -> impl Iterator<Item = &str> {
    let opened = text.split("${").skip(1);
    let closed = opened.map_while(|rest| rest.split_once('}'));
    closed.map(|(name, _)| name)
}

/// Fills in every name `values` holds. One it does not hold, and one that is
/// never closed, stay as they are.
pub fn fill(text: &str, values: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("${") {
        let Some((name, tail)) = after.split_once('}') else {
            break;
        };
        out.push_str(before);
        match values.get(name) {
            Some(value) => out.push_str(value),
            None => out.push_str(&format!("${{{name}}}")),
        }
        rest = tail;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_names_are_filled_in_and_the_rest_is_left_alone() {
        let values = BTreeMap::from([("a", "1"), ("empty", "")]);
        let values = values
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()));
        let values = values.collect();
        let text = "x${a}${a}-${empty}-${b}";
        assert_eq!(names(text).collect::<Vec<_>>(), ["a", "a", "empty", "b"]);
        assert_eq!(fill(text, &values), "x11--${b}");
        assert_eq!(fill("plain", &values), "plain");
        // One that is never closed is no name.
        assert_eq!(names("${b} ${a").collect::<Vec<_>>(), ["b"]);
        assert_eq!(fill("${b} ${a", &values), "${b} ${a");
    }
}
