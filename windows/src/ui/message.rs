//! What the page may say to the app. A message is only taken when it is exactly one of these.

use serde_json::Value;

#[derive(Debug, PartialEq)]
pub enum FromPage {
    /// A command of the contract, checked; the answer goes back with `id`.
    Command { id: u64, cmd: Value },
    /// The page has started and wants the state.
    Ready,
    /// The page has drawn what it was told to show.
    Rendered,
    Close,
    OpenSettings(Option<String>),
    OpenSignIn,
    /// Something is typed in the page, or it asks something: it must not go away now.
    Holds(bool),
}

enum Field {
    Bool,
    /// More than 0, at most 1 year, also a part of a minute; or null.
    Minutes,
    /// Bytes per second, up to 1 TB/s.
    Rate,
    /// Not empty, at most this many characters.
    Text(usize),
}
use Field::*;

/// Every command of ui-contract.md, with its fields.
const COMMANDS: &[(&str, &[(&str, Field)])] = &[
    ("signIn", &[]),
    ("cancelSignIn", &[]),
    ("signInAgain", &[]),
    ("signOut", &[("confirmed", Bool)]),
    ("syncNow", &[]),
    ("pause", &[("minutes", Minutes)]),
    ("resume", &[]),
    ("openFolder", &[]),
    ("openWeb", &[]),
    ("openLog", &[]),
    ("openBlocklistFile", &[]),
    ("showItem", &[("path", Text(32_767))]),
    ("retry", &[("id", Text(40_000))]),
    ("dismiss", &[("id", Text(40_000))]),
    ("heldRemovals", &[]),
    ("approveRemovals", &[("token", Text(1_000))]),
    ("setStartAtLogin", &[("on", Bool)]),
    ("setAutoUpdate", &[("on", Bool)]),
    ("setLimits", &[("upload", Rate), ("download", Rate)]),
    ("addBlocked", &[("pattern", Text(1_000))]),
    ("removeBlocked", &[("pattern", Text(1_000))]),
    ("checkUpdate", &[]),
    ("openReleaseNotes", &[]),
    ("quit", &[]),
];

fn fits(f: &Field, v: &Value) -> bool {
    match f {
        Bool => v.is_boolean(),
        Minutes => v.is_null() || v.as_f64().is_some_and(|m| m > 0.0 && m <= 525_600.0),
        Rate => v.as_u64().is_some_and(|b| b <= 1 << 40),
        Text(max) => v.as_str().is_some_and(|s| !s.is_empty() && s.chars().count() <= *max),
    }
}

/// Exactly a command of the contract: its name, all of its fields, nothing else.
fn check(cmd: &Value) -> Result<(), String> {
    let map = cmd.as_object().ok_or("not an object")?;
    let name = map.get("cmd").and_then(Value::as_str).ok_or("no command name")?;
    let (_, fields) = COMMANDS.iter().find(|(n, _)| *n == name).ok_or("unknown command")?;
    if map.len() != fields.len() + 1 || !fields.iter().all(|(f, kind)| map.get(*f).is_some_and(|v| fits(kind, v))) {
        return Err(format!("wrong fields for {name}"));
    }
    Ok(())
}

pub fn parse(json: &str) -> Result<FromPage, String> {
    if json.len() > 200_000 {
        return Err("too long".into());
    }
    let v: Value = serde_json::from_str(json).map_err(|_| "not JSON")?;
    let map = v.as_object().ok_or("not an object")?;
    if let Some(cmd) = map.get("cmd") {
        let id = map.get("id").and_then(Value::as_u64).filter(|_| map.len() == 2).ok_or("no id")?;
        check(cmd)?;
        return Ok(FromPage::Command { id, cmd: cmd.clone() });
    }
    let page = match map.get("page") {
        None | Some(Value::Null) => None,
        Some(p) => Some(p.as_str().filter(|p| ["attention", "general", "blocked", "about"].contains(p)).ok_or("unknown page")?.to_string()),
    };
    match map.get("ui").and_then(Value::as_str) {
        Some("ready") => Ok(FromPage::Ready),
        Some("rendered") => Ok(FromPage::Rendered),
        Some("close") => Ok(FromPage::Close),
        Some("openSettings") => Ok(FromPage::OpenSettings(page)),
        Some("openSignIn") => Ok(FromPage::OpenSignIn),
        Some("holds") => map.get("on").and_then(Value::as_bool).map(FromPage::Holds).ok_or("holds: yes or no?".into()),
        _ => Err("unknown message".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn example(name: &str, fields: &[(&str, Field)]) -> Value {
        let mut m = serde_json::Map::from_iter([("cmd".to_string(), json!(name))]);
        for (f, kind) in fields {
            m.insert(f.to_string(), match kind { Bool => json!(true), Minutes => json!(60), Rate => json!(0), Text(_) => json!("a") });
        }
        Value::Object(m)
    }
    fn say(cmd: Value) -> Result<FromPage, String> {
        parse(&json!({ "id": 7, "cmd": cmd }).to_string())
    }

    /// Also shows that ui_api.rs understands every command that the page can send.
    #[test]
    fn every_command_of_the_contract_is_taken() {
        assert_eq!(COMMANDS.len(), 24);
        for (name, fields) in COMMANDS {
            let cmd = example(name, fields);
            assert_eq!(say(cmd.clone()), Ok(FromPage::Command { id: 7, cmd: cmd.clone() }), "{name}");
            let r: Result<crate::ui_api::Command, _> = serde_json::from_value(cmd);
            assert!(r.is_ok(), "ui_api::Command does not know {name}: {:?}", r.err());
        }
        for minutes in [json!(null), json!(1.5), json!(0.1)] {
            let cmd = json!({ "cmd": "pause", "minutes": minutes });
            assert!(say(cmd.clone()).is_ok() && serde_json::from_value::<crate::ui_api::Command>(cmd).is_ok(), "{minutes}");
        }
    }

    #[test]
    fn a_command_with_a_missing_wrong_or_extra_field_is_refused() {
        for (name, fields) in COMMANDS {
            let mut more = example(name, fields);
            more["extra"] = json!(1);
            assert!(say(more).is_err(), "{name} with one more field");
            for (f, _) in *fields {
                let mut less = example(name, fields);
                less.as_object_mut().unwrap().remove(*f);
                assert!(say(less).is_err(), "{name} without {f}");
                let mut wrong = example(name, fields);
                wrong[*f] = json!({ "a": 1 });
                assert!(say(wrong).is_err(), "{name} with a wrong {f}");
            }
        }
        for bad in [
            json!({ "cmd": "pause", "minutes": 0 }),
            json!({ "cmd": "pause", "minutes": -5 }),
            json!({ "cmd": "pause", "minutes": -0.5 }),
            json!({ "cmd": "pause", "minutes": 525_601 }),
            json!({ "cmd": "pause", "minutes": "60" }),
            json!({ "cmd": "setLimits", "upload": -1, "download": 0 }),
            json!({ "cmd": "showItem", "path": "" }),
            json!({ "cmd": "addBlocked", "pattern": "x".repeat(1001) }),
            json!({ "cmd": "signOut", "confirmed": "true" }),
        ] {
            assert!(say(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn anything_else_is_refused() {
        for bad in [
            "", "null", "[]", "1", "{", "{}", r#""quit""#, r#"{"cmd":"quit"}"#, r#"{"id":1,"cmd":"quit"}"#, r#"{"id":1,"cmd":{}}"#,
            r#"{"id":1,"cmd":{"cmd":"runProgram","path":"cmd.exe"}}"#, r#"{"id":1,"cmd":{"cmd":"Quit"}}"#, r#"{"id":-1,"cmd":{"cmd":"quit"}}"#,
            r#"{"id":1,"cmd":{"cmd":"quit"},"ui":"close"}"#, r#"{"ui":"navigate"}"#, r#"{"ui":"openSettings","page":"../x"}"#, r#"{"ui":"openSettings","page":3}"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(parse(&format!(r#"{{"ui":"close","x":"{}"}}"#, "a".repeat(200_000))).is_err());
    }

    #[test]
    fn messages_about_the_windows() {
        assert_eq!(parse(r#"{"ui":"ready"}"#), Ok(FromPage::Ready));
        assert_eq!(parse(r#"{"ui":"close"}"#), Ok(FromPage::Close));
        assert_eq!(parse(r#"{"ui":"holds","on":true}"#), Ok(FromPage::Holds(true)));
        assert!(parse(r#"{"ui":"holds"}"#).is_err() && parse(r#"{"ui":"holds","on":"yes"}"#).is_err());
        assert_eq!(parse(r#"{"ui":"openSettings","page":null}"#), Ok(FromPage::OpenSettings(None)));
        assert_eq!(parse(r#"{"ui":"openSettings","page":"attention"}"#), Ok(FromPage::OpenSettings(Some("attention".into()))));
    }
}
