//! Parse only the fields needed from `gh auth status --json hosts`.
//! Never return raw helper output or a deserializer error to the caller.

use super::GithubAuthReason;
use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer};
use std::marker::PhantomData;

pub(super) fn account_for_host(
    bytes: &[u8],
    host: &str,
) -> Result<Option<String>, GithubAuthReason> {
    let JsonObject(status) = serde_json::from_slice::<JsonObject<GhAuthStatus>>(bytes)
        .map_err(|_| GithubAuthReason::GhMalformedOutput)?;
    status.account(host)
}

// Serde's default struct visitor accepts positional arrays too. Only
// named fields can be used as evidence of an account or active status.
struct JsonObject<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for JsonObject<T> {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = JsonObject<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(JsonObject)
            }
        }

        input.deserialize_map(ObjectVisitor(PhantomData))
    }
}

#[derive(Deserialize)]
struct GhAuthStatus {
    #[serde(deserialize_with = "host_entries")]
    hosts: HostEntries,
}

type HostEntries = Vec<(String, Vec<JsonObject<GhHost>>)>;

// A map would silently keep only the last JSON member for a repeated
// hostname. Preserve every entry for the case-insensitive ambiguity check.
fn host_entries<'de, D: Deserializer<'de>>(input: D) -> Result<HostEntries, D::Error> {
    struct Hosts;

    impl<'de> Visitor<'de> for Hosts {
        type Value = HostEntries;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("accounts grouped by hostname")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut hosts = Vec::new();
            while let Some(entry) = map.next_entry()? {
                hosts.push(entry);
            }
            Ok(hosts)
        }
    }

    input.deserialize_map(Hosts)
}

#[derive(Deserialize)]
struct GhHost {
    user: Option<String>,
    login: Option<String>,
    active: Option<bool>,
    state: Option<String>,
}

impl GhAuthStatus {
    fn account(&self, host: &str) -> Result<Option<String>, GithubAuthReason> {
        if self.hosts.is_empty() {
            return Err(GithubAuthReason::GhLoggedOut);
        }
        let mut matching = self
            .hosts
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(host));
        let (_, entries) = matching.next().ok_or(GithubAuthReason::GhHostAmbiguous)?;
        if matching.next().is_some() {
            return Err(GithubAuthReason::GhHostAmbiguous);
        }
        // New gh versions expose the active account. Older versions may
        // report just a single login. Never attribute a token to the first
        // account in an ambiguous list.
        let mut active = entries
            .iter()
            .filter(|JsonObject(entry)| entry.active == Some(true));
        let entry = match active.next() {
            Some(JsonObject(entry)) if active.next().is_none() => entry,
            Some(_) => return Err(GithubAuthReason::GhMalformedOutput),
            None => match entries.as_slice() {
                [JsonObject(entry)] if entry.active.is_none() => entry,
                _ if entries
                    .iter()
                    .any(|JsonObject(entry)| entry.active.is_none()) =>
                {
                    return Err(GithubAuthReason::GhMalformedOutput);
                }
                _ => return Err(GithubAuthReason::GhLoggedOut),
            },
        };
        if entry
            .state
            .as_deref()
            .is_some_and(|state| !state.eq_ignore_ascii_case("success"))
        {
            return Err(GithubAuthReason::GhLoggedOut);
        }
        if let (Some(user), Some(login)) = (&entry.user, &entry.login)
            && !user.eq_ignore_ascii_case(login)
        {
            return Err(GithubAuthReason::GhMalformedOutput);
        }
        let account = entry.user.as_ref().or(entry.login.as_ref());
        // A legacy login can omit an active flag. An object with no
        // recognized evidence of authentication is not a legacy login.
        if account.is_none() && entry.active.is_none() && entry.state.is_none() {
            return Err(GithubAuthReason::GhMalformedOutput);
        }
        if account.is_some_and(|name| {
            name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'[' | b']'))
        }) {
            return Err(GithubAuthReason::GhMalformedOutput);
        }
        Ok(account.cloned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;

    #[test]
    fn status_requires_objects_and_unique_named_fields() {
        for status in [
            r#"[{"github.com":[{"login":"one","active":true}]}]"#,
            r#"{"hosts":{"github.com":[["one",null,true,"success"]]}}"#,
            r#"{"hosts":{"github.com":[{"login":"a","login":"b"}]}}"#,
            r#"{"hosts":{"github.com":[{"active":true,"active":false}]}}"#,
            r#"{"hosts":{},"hosts":{"github.com":[{"user":"one"}]}}"#,
        ] {
            assert_eq!(
                account_for_host(status.as_bytes(), "github.com"),
                Err(GithubAuthReason::GhMalformedOutput)
            );
        }
    }

    #[test]
    fn status_allows_legacy_login_and_ignores_unrelated_fields() {
        let status =
            br#"{"hosts":{"github.com":[{"login":"octocat","gitProtocol":"https","other":[1]}]}}"#;
        assert_eq!(
            account_for_host(status, "github.com"),
            Ok(Some("octocat".into()))
        );
    }

    #[test]
    fn status_uses_active_login_and_rejects_unavailable_or_ambiguous_entries() -> Result<()> {
        let status = |entries: &str| -> Result<GhAuthStatus> {
            Ok(serde_json::from_str(&format!(
                r#"{{"hosts":{{"GitHub.com":{entries}}}}}"#
            ))?)
        };
        let accounts = status(
            r#"[{"user":"first","active":false},{"login":"second","active":true,"state":"success"}]"#,
        )?;
        assert_eq!(accounts.account("github.com"), Ok(Some("second".into())));
        assert_eq!(
            accounts.account("elsewhere.example"),
            Err(GithubAuthReason::GhHostAmbiguous)
        );
        for entries in ["[]", r#"[{"active":false}]"#, r#"[{"state":"error"}]"#] {
            assert_eq!(
                status(entries)?.account("github.com"),
                Err(GithubAuthReason::GhLoggedOut)
            );
        }
        for entries in [
            r#"[{"active":true},{"active":true}]"#,
            r#"[{"user":"one"},{"user":"two"}]"#,
            r#"[{"user":"one","login":"two","active":true}]"#,
            r#"[{}]"#,
            r#"[{"user":"name\nextra"}]"#,
        ] {
            assert_eq!(
                status(entries)?.account("github.com"),
                Err(GithubAuthReason::GhMalformedOutput)
            );
        }
        Ok(())
    }
}
