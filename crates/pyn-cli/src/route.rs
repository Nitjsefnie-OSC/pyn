//! Addresses of the server's API. A name reaches a path only as an encoded segment, so it can never address another route.

use std::fmt::Display;

/// The path of a request: fixed text, or a template filled by `route`.
#[derive(Debug, Clone)]
pub struct Route {
    path: String,
    /// Why no request can be made to it, reported when the call is sent.
    refused: Option<String>,
}

impl From<&'static str> for Route {
    fn from(path: &'static str) -> Self {
        Self {
            path: path.to_string(),
            refused: None,
        }
    }
}

impl From<&Route> for Route {
    fn from(route: &Route) -> Self {
        route.clone()
    }
}

impl Route {
    /// This address with `tail` after it.
    pub fn join(&self, tail: impl Into<Route>) -> Route {
        let tail = tail.into();
        Route {
            path: format!("{}{}", self.path, tail.path),
            refused: self.refused.clone().or(tail.refused),
        }
    }

    pub fn into_parts(self) -> (String, Option<String>) {
        (self.path, self.refused)
    }
}

/// Fills `template` with `names` in order: `{}` takes one segment, `{*}` a name whose slashes separate segments, such as a
/// branch. `{owner}`, `{name}` (a repository's) and `{repo}` (`owner/name`) may spell a space `%20`, as in an address.
pub fn route(template: &'static str, names: &[&dyn Display]) -> Route {
    let mut out = Route::from("");
    let mut names = names.iter();
    let mut rest = template;
    while let Some((fixed, tail)) = rest.split_once('{') {
        let (hole, tail) = tail.split_once('}').unwrap_or((tail, ""));
        out.path.push_str(fixed);
        rest = tail;
        let mut name = names.next().map(ToString::to_string).unwrap_or_default();
        if matches!(hole, "owner" | "name" | "repo") {
            name = name.replace("%20", " ");
        }
        let segments: Vec<&str> = match hole {
            "repo" | "*" => name.split('/').collect(),
            _ => vec![&name],
        };
        // A URL drops `.` and `..` even when they are percent-encoded.
        let dropped = segments.iter().any(|s| matches!(*s, "" | "." | ".."));
        if dropped || (hole == "repo" && segments.len() != 2) {
            out.refused
                .get_or_insert_with(|| format!("{name:?} is not a name the server can hold"));
        }
        let encoded: Vec<_> = segments.into_iter().map(encode).collect();
        out.path.push_str(&encoded.join("/"));
    }
    out.path.push_str(rest);
    out
}

/// Percent-encodes every byte that could end a path segment or change its meaning.
fn encode(segment: &str) -> String {
    let mut out = String::new();
    for b in segment.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'@' | b'+' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn made(template: &'static str, names: &[&dyn Display]) -> Result<String, String> {
        let (path, refused) = route(template, names).into_parts();
        refused.map_or(Ok(path), Err)
    }

    #[test]
    fn a_name_stays_inside_its_segment() {
        for (name, segment) in [
            ("bob", "bob"),
            ("../../game", "..%2F..%2Fgame"),
            ("a?b#c", "a%3Fb%23c"),
            ("%2e%2e", "%252e%252e"),
            ("a b\\é", "a%20b%5C%C3%A9"),
            ("a@b+c.d", "a@b+c.d"),
        ] {
            assert_eq!(
                made("/v1/orgs/{}/members/{}", &[&"acme", &name]),
                Ok(format!("/v1/orgs/acme/members/{segment}"))
            );
        }
        assert_eq!(made("/v1/tokens/{}", &[&7]), Ok("/v1/tokens/7".into()));
    }

    #[test]
    fn slashes_separate_only_where_the_template_says() {
        assert_eq!(
            made("/branches/{*}", &[&"feature/a?b"]),
            Ok("/branches/feature/a%3Fb".into())
        );
        assert_eq!(
            made("/v1/repos/{repo}/teams", &[&"acme/game"]),
            Ok("/v1/repos/acme/game/teams".into())
        );
        for repo in ["game", "acme/game/branches", "acme/", "../game", "acme/.."] {
            assert!(made("/v1/repos/{repo}", &[&repo]).is_err(), "{repo}");
        }
    }

    #[test]
    fn only_an_address_spells_a_space_encoded() {
        for (template, name, path) in [
            (
                "/{repo}",
                "Test%20Studio/my%20game",
                "/Test%20Studio/my%20game",
            ),
            ("/{repo}", "Test Studio/my game", "/Test%20Studio/my%20game"),
            ("/{owner}", "Test%20Studio", "/Test%20Studio"),
            ("/{name}", "my%20game%2e", "/my%20game%252e"),
            ("/{name}", "a%20b/c", "/a%20b%2Fc"),
            ("/{*}", "a%20b/c", "/a%2520b/c"),
            ("/{}", "a%20b", "/a%2520b"),
        ] {
            assert_eq!(
                made(template, &[&name]),
                Ok(path.into()),
                "{template} {name}"
            );
        }
    }

    #[test]
    fn dot_segments_and_empty_names_are_refused() {
        for name in ["", ".", ".."] {
            assert!(made("/v1/users/{}", &[&name]).is_err(), "{name:?}");
            let branch = format!("a/{name}/b");
            assert!(made("/branches/{*}", &[&branch]).is_err(), "{branch:?}");
        }
        let joined = route("/v1/repos/{repo}", &[&"../.."]).join("/me");
        assert!(joined.into_parts().1.is_some());
    }
}
