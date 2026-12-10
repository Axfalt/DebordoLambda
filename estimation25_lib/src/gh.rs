//! Watchtower readings collected by Gest'Hordes (GH), through the routes of its own add-on: one
//! read of the key owner's current town and day, and one write of one watchtower (`tdg`) and one
//! J+1 (`planif`) reading per call. HTTP is left to the callers.
//!
//! GH treats every write as a reading taken in the game: it deletes the entries that contradict
//! it and returns them in `supprimeesTdg` / `supprimeesPlanif` ([`GhWriteResult`]).

use crate::inference::Reading;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use std::fmt;

pub const GH_API: &str = "https://gesthordes.fr";
pub const READ_PATH: &str = "/scriptTourDeGuet";
pub const WRITE_PATH: &str = "/scriptTourDeGuet/enregistrer";
/// GH rejects requests without a source.
pub const SOURCE_HEADER: &str = "X-Source";
/// The value the GH dev asked for: the Tampermonkey userscript's, `gesthordes-userscript/<version>`
/// (`enteteSource()` in `https://gesthordes.fr/userscript/gesthordes.user.js`, the version being
/// the script's `@version`). The browser add-on appends `+firefox` / `+chrome` to the version; the
/// userscript doesn't. Follow the userscript's version here when it changes.
pub const SOURCE_VALUE: &str = "gesthordes-userscript/4.8.0";

#[must_use]
pub fn read_url() -> String {
    format!("{GH_API}{READ_PATH}")
}

#[must_use]
pub fn write_url() -> String {
    format!("{GH_API}{WRITE_PATH}")
}

/// A number GH may send as a JSON number or a numeric string.
#[derive(Deserialize)]
#[serde(untagged)]
enum Lenient {
    Int(i64),
    Float(f64),
    Text(String),
    Bool(bool),
}

impl Lenient {
    fn int(self) -> Option<i64> {
        match self {
            Lenient::Int(v) => Some(v),
            Lenient::Float(v) if v.fract() == 0.0 => Some(v as i64),
            Lenient::Text(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
}

fn int<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    Lenient::deserialize(d)?
        .int()
        .ok_or_else(|| serde::de::Error::custom("nombre attendu"))
}

fn opt_int<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    Ok(Option::<Lenient>::deserialize(d)?.and_then(Lenient::int))
}

fn percent<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let v = int(d)?;
    u32::try_from(v).map_err(|_| serde::de::Error::custom(format!("pourcentage invalide : {v}")))
}

fn flag<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    match Lenient::deserialize(d)? {
        Lenient::Bool(b) => Ok(b),
        other => other
            .int()
            .map(|v| v != 0)
            .ok_or_else(|| serde::de::Error::custom("booléen attendu")),
    }
}

fn lines<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<GhLine>, D::Error> {
    Ok(Option::<Vec<GhLine>>::deserialize(d)?.unwrap_or_default())
}

/// One GH entry. Entries can be typed by hand, so either bound may be missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GhLine {
    #[serde(deserialize_with = "percent")]
    pub val_pourcentage: u32,
    #[serde(default, deserialize_with = "opt_int")]
    pub min_estim: Option<i64>,
    #[serde(default, deserialize_with = "opt_int")]
    pub max_estim: Option<i64>,
}

impl GhLine {
    /// The reading, when both bounds are given.
    #[must_use]
    pub fn reading(&self) -> Option<Reading> {
        Some(Reading {
            pct: self.val_pourcentage,
            min: self.min_estim?,
            max: self.max_estim?,
        })
    }
}

impl From<Reading> for GhLine {
    fn from(r: Reading) -> Self {
        GhLine {
            val_pourcentage: r.pct,
            min_estim: Some(r.min),
            max_estim: Some(r.max),
        }
    }
}

/// GH's watchtower page of the key owner's town on its current day `jour`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GhTdg {
    #[serde(deserialize_with = "int")]
    pub jour: i64,
    /// `false` when GH's lists are not those of the current day.
    #[serde(deserialize_with = "flag")]
    pub a_jour: bool,
    #[serde(default, deserialize_with = "flag")]
    pub hard: bool,
    /// Readings of the attack of `jour`, taken on `jour`.
    #[serde(default, deserialize_with = "lines")]
    pub tdg: Vec<GhLine>,
    /// J+1 readings of the attack of `jour + 1`, taken on `jour`.
    #[serde(default, deserialize_with = "lines")]
    pub planif: Vec<GhLine>,
    /// J+1 readings of the attack of `jour`, taken on `jour - 1`. Read-only.
    #[serde(default, deserialize_with = "lines")]
    pub planif_veille: Vec<GhLine>,
}

/// Complete entries sorted by percentage; none when the lists are stale.
fn readings(lines: &[GhLine], a_jour: bool) -> Vec<Reading> {
    if !a_jour {
        return Vec::new();
    }
    let mut out: Vec<Reading> = lines.iter().filter_map(GhLine::reading).collect();
    out.sort_unstable_by_key(|r| r.pct);
    out
}

impl GhTdg {
    /// Readings of the attack of `jour`, taken on `jour`.
    #[must_use]
    pub fn today(&self) -> Vec<Reading> {
        readings(&self.tdg, self.a_jour)
    }

    /// J+1 readings of the attack of `jour + 1`, taken on `jour`.
    #[must_use]
    pub fn planner(&self) -> Vec<Reading> {
        readings(&self.planif, self.a_jour)
    }

    /// J+1 readings of the attack of `jour`, taken on `jour - 1`.
    #[must_use]
    pub fn eve_planner(&self) -> Vec<Reading> {
        readings(&self.planif_veille, self.a_jour)
    }
}

/// What a write returns: GH's new state and the entries it deleted because they contradicted the
/// written readings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhWriteResult {
    pub state: GhTdg,
    pub deleted_tdg: Vec<GhLine>,
    pub deleted_planif: Vec<GhLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GhError {
    /// `{retour: 0, lib}`: GH refused the request (no town, unknown key, …).
    Refused(String),
    /// `{success: false, status, message}`.
    Failed {
        status: Option<i64>,
        message: String,
    },
    /// The body is not one of GH's envelopes, or its data has an unexpected shape.
    Format(String),
}

impl fmt::Display for GhError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GhError::Refused(lib) => write!(f, "Gest'Hordes a refusé la requête : {lib}"),
            GhError::Failed {
                status: Some(status),
                message,
            } => write!(f, "Gest'Hordes a répondu {status} : {message}"),
            GhError::Failed {
                status: None,
                message,
            } => write!(f, "Gest'Hordes a répondu une erreur : {message}"),
            GhError::Format(e) => write!(f, "réponse Gest'Hordes inattendue : {e}"),
        }
    }
}

impl std::error::Error for GhError {}

fn text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(v) => v.to_string(),
    }
}

/// The `data` of a success envelope.
fn unwrap_envelope(body: &str) -> Result<Value, GhError> {
    let mut value: Value =
        serde_json::from_str(body).map_err(|e| GhError::Format(e.to_string()))?;
    let retour = value
        .get("retour")
        .and_then(|r| Lenient::deserialize(r).ok()?.int());
    match retour {
        Some(1) => return Ok(value.get_mut("data").map(Value::take).unwrap_or_default()),
        Some(_) => return Err(GhError::Refused(text(value.get("lib")))),
        None => {}
    }
    if value.get("success") == Some(&Value::Bool(false)) {
        return Err(GhError::Failed {
            status: value.get("status").and_then(Value::as_i64),
            message: text(value.get("message")),
        });
    }
    Err(GhError::Format(format!(
        "enveloppe inconnue : {}",
        body.chars().take(200).collect::<String>()
    )))
}

fn from_data<T: for<'de> Deserialize<'de>>(data: Value) -> Result<T, GhError> {
    serde_json::from_value(data).map_err(|e| GhError::Format(e.to_string()))
}

/// Reads the response of [`READ_PATH`].
///
/// # Errors
///
/// The [`GhError`] of an error envelope or of an unexpected body.
pub fn read_from_json(body: &str) -> Result<GhTdg, GhError> {
    from_data(unwrap_envelope(body)?)
}

/// Reads the response of [`WRITE_PATH`].
///
/// # Errors
///
/// The [`GhError`] of an error envelope or of an unexpected body.
pub fn write_from_json(body: &str) -> Result<GhWriteResult, GhError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Written {
        tour_de_guet: GhTdg,
        #[serde(default, deserialize_with = "lines")]
        supprimees_tdg: Vec<GhLine>,
        #[serde(default, deserialize_with = "lines")]
        supprimees_planif: Vec<GhLine>,
    }

    let written: Written = from_data(unwrap_envelope(body)?)?;
    Ok(GhWriteResult {
        state: written.tour_de_guet,
        deleted_tdg: written.supprimees_tdg,
        deleted_planif: written.supprimees_planif,
    })
}

/// Body of [`READ_PATH`].
#[must_use]
pub fn read_body(user_key: &str) -> String {
    json!({ "key": user_key }).to_string()
}

/// Body of [`WRITE_PATH`]: at most one watchtower reading and one J+1 reading of day `jour`.
#[must_use]
pub fn write_body(
    user_key: &str,
    jour: i64,
    tdg: Option<Reading>,
    planif: Option<Reading>,
) -> String {
    let line = |r: Option<Reading>| {
        r.map(|r| json!({ "val_pourcentage": r.pct, "min_estim": r.min, "max_estim": r.max }))
    };
    json!({ "key": user_key, "jour": jour, "tdg": line(tdg), "planif": line(planif) }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shape of a read response, from the add-on's code (no real capture yet).
    const READ: &str = r#"{"retour":1,"data":{"jour":17,"aJour":true,"hard":false,
        "tdg":[{"valPourcentage":42,"minEstim":3712,"maxEstim":4507},
               {"valPourcentage":33,"minEstim":3666,"maxEstim":4555},
               {"valPourcentage":100,"minEstim":3869,"maxEstim":null}],
        "planif":[{"valPourcentage":0,"minEstim":3900,"maxEstim":5000}],
        "planifVeille":[{"valPourcentage":0,"minEstim":3460,"maxEstim":4640},
                        {"valPourcentage":4,"minEstim":3460,"maxEstim":4620}]}}"#;

    fn reading(pct: u32, min: i64, max: i64) -> Reading {
        Reading { pct, min, max }
    }

    #[test]
    fn test_read_maps_each_list_sorted() {
        let gh = read_from_json(READ).unwrap();
        assert_eq!((gh.jour, gh.a_jour, gh.hard), (17, true, false));
        // The incomplete 100 % entry is kept as a line but gives no reading.
        assert_eq!(gh.tdg.len(), 3);
        assert_eq!(
            gh.today(),
            vec![reading(33, 3666, 4555), reading(42, 3712, 4507)]
        );
        assert_eq!(gh.planner(), vec![reading(0, 3900, 5000)]);
        assert_eq!(
            gh.eve_planner(),
            vec![reading(0, 3460, 4640), reading(4, 3460, 4620)]
        );
    }

    #[test]
    fn test_stale_state_gives_no_readings() {
        let gh = read_from_json(&READ.replace(r#""aJour":true"#, r#""aJour":false"#)).unwrap();
        assert!(!gh.a_jour);
        assert!(gh.today().is_empty());
        assert!(gh.planner().is_empty());
        assert!(gh.eve_planner().is_empty());
    }

    #[test]
    fn test_numbers_as_strings_and_missing_lists() {
        let body = r#"{"retour":"1","data":{"jour":"9","aJour":1,
            "tdg":[{"valPourcentage":"100","minEstim":"812","maxEstim":"905"}],
            "planif":null}}"#;
        let gh = read_from_json(body).unwrap();
        assert_eq!((gh.jour, gh.a_jour, gh.hard), (9, true, false));
        assert_eq!(gh.today(), vec![reading(100, 812, 905)]);
        assert!(gh.planif.is_empty() && gh.planif_veille.is_empty());
    }

    #[test]
    fn test_error_envelopes() {
        assert_eq!(
            read_from_json(r#"{"retour":0,"lib":"Vous n'êtes pas incarné."}"#),
            Err(GhError::Refused("Vous n'êtes pas incarné.".into()))
        );
        assert_eq!(
            read_from_json(r#"{"success":false,"status":403,"message":"X-Source manquant"}"#),
            Err(GhError::Failed {
                status: Some(403),
                message: "X-Source manquant".into()
            })
        );
        assert!(matches!(
            read_from_json("<html>502</html>"),
            Err(GhError::Format(_))
        ));
        assert!(matches!(
            read_from_json(r#"{"foo":1}"#),
            Err(GhError::Format(_))
        ));
        // A success envelope whose data lacks the day.
        assert!(matches!(
            read_from_json(r#"{"retour":1,"data":{"aJour":true}}"#),
            Err(GhError::Format(_))
        ));
    }

    #[test]
    fn test_write_result_lists_deleted_entries() {
        let body = r#"{"retour":1,"data":{
            "tourDeGuet":{"jour":17,"aJour":true,"hard":true,"tdg":[],"planif":[],"planifVeille":[]},
            "supprimeesTdg":[{"valPourcentage":42,"minEstim":3700,"maxEstim":4507}],
            "supprimeesPlanif":[]}}"#;
        let written = write_from_json(body).unwrap();
        assert!(written.state.hard);
        assert_eq!(
            written.deleted_tdg,
            vec![GhLine::from(reading(42, 3700, 4507))]
        );
        assert!(written.deleted_planif.is_empty());
    }

    #[test]
    fn test_bodies_use_snake_case() {
        let read: Value = serde_json::from_str(&read_body("abc")).unwrap();
        assert_eq!(read, json!({ "key": "abc" }));

        let write: Value =
            serde_json::from_str(&write_body("abc", 17, Some(reading(42, 3712, 4507)), None))
                .unwrap();
        assert_eq!(
            write,
            json!({
                "key": "abc",
                "jour": 17,
                "tdg": { "val_pourcentage": 42, "min_estim": 3712, "max_estim": 4507 },
                "planif": null,
            })
        );
    }

    #[test]
    fn test_urls() {
        assert_eq!(read_url(), "https://gesthordes.fr/scriptTourDeGuet");
        assert_eq!(
            write_url(),
            "https://gesthordes.fr/scriptTourDeGuet/enregistrer"
        );
    }

    #[test]
    fn test_source_is_the_userscripts() {
        assert_eq!(
            (SOURCE_HEADER, SOURCE_VALUE),
            ("X-Source", "gesthordes-userscript/4.8.0")
        );
    }
}
