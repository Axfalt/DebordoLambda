//! Watchtower readings collected by `MyHordes` Optimizer (MHO). The payload of `day` holds the
//! readings of that day's attack (`estim`) and the J+1 readings of the next one (`planif`), so one
//! attack needs two payloads (see [`attack_input`]). HTTP is left to the callers.
//!
//! A write (`POST`) sends a whole payload, so [`MhoEstimations`] keeps every field it read, and
//! [`MhoEstimations::with_added`] only fills percentages that hold no reading yet.

use crate::engine::rounds_for_percent;
use crate::inference::{EstimationError, EstimationInput, Reading};
use crate::parse::{InputOverrides, fetched_input};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

pub const MHO_API: &str = "https://api.myhordesoptimizer.fr";
/// MHO rejects requests without an origin (`No Mho-Origin ...`, HTTP 400).
pub const ORIGIN_HEADER: (&str, &str) = ("Mho-Origin", "website");

/// URL of the readings shown on `day` in `town_id`.
#[must_use]
pub fn estimations_url(day: i64, town_id: i64) -> String {
    format!("{MHO_API}/AttaqueEstimation/Estimations/{day}?townId={town_id}")
}

/// URL that saves a whole payload ([`MhoEstimations::to_json`]) of `town_id`.
#[must_use]
pub fn post_url(town_id: i64) -> String {
    format!("{MHO_API}/AttaqueEstimation/Estimations?townId={town_id}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MhoValue {
    pub min: i64,
    pub max: i64,
}

/// `EstimationRequestDto`: what the watchtower showed on `day`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MhoEstimations {
    pub day: i64,
    /// Readings of the attack of `day`, taken on `day` (`EstimationsDto`).
    #[serde(default)]
    pub estim: BTreeMap<String, Option<MhoValue>>,
    /// J+1 readings of the attack of `day + 1`, taken on `day`.
    #[serde(default)]
    pub planif: BTreeMap<String, Option<MhoValue>>,
    /// Every other field (`estimSouls`, `planifSouls`, `estimSpaLevel`, `planifSpaLevel`, …),
    /// unused here but sent back as read by a write.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MhoError {
    /// No number of citizens displays this percentage, so MHO has no key for it.
    InvalidPercent(u32),
    /// The payload already holds another reading at this percentage.
    Occupied { existing: Reading, new: Reading },
}

impl fmt::Display for MhoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MhoError::InvalidPercent(pct) => write!(f, "pourcentage {pct}% inconnu de MHO."),
            MhoError::Occupied { existing, new } => write!(
                f,
                "MHO a déjà {} - {} à {}%, {} - {} n'est pas écrit.",
                existing.min, existing.max, existing.pct, new.min, new.max
            ),
        }
    }
}

impl std::error::Error for MhoError {}

fn key(pct: u32) -> String {
    format!("_{pct}")
}

/// Adds `readings` to the empty keys of `values`, leaving every existing reading as it is.
fn add(
    values: &mut BTreeMap<String, Option<MhoValue>>,
    readings: &[Reading],
) -> Result<(), MhoError> {
    for &new in readings {
        if rounds_for_percent(new.pct).is_none() {
            return Err(MhoError::InvalidPercent(new.pct));
        }
        let value = MhoValue {
            min: new.min,
            max: new.max,
        };
        let slot = values.entry(key(new.pct)).or_insert(None);
        match *slot {
            None => *slot = Some(value),
            Some(v) if v == value => {}
            Some(v) => {
                let existing = Reading {
                    pct: new.pct,
                    min: v.min,
                    max: v.max,
                };
                return Err(MhoError::Occupied { existing, new });
            }
        }
    }
    Ok(())
}

/// `{"_33": {"min": 2047, "max": 2749}, "_38": null, …}` → readings sorted by percentage.
fn readings(values: &BTreeMap<String, Option<MhoValue>>) -> Vec<Reading> {
    let mut out: Vec<Reading> = values
        .iter()
        .filter_map(|(key, value)| {
            let pct = key.strip_prefix('_')?.parse().ok()?;
            let v = (*value)?;
            Some(Reading {
                pct,
                min: v.min,
                max: v.max,
            })
        })
        .collect();
    out.sort_unstable_by_key(|r| r.pct);
    out
}

impl MhoEstimations {
    /// # Errors
    ///
    /// The `serde_json` error when the body is not an `EstimationRequestDto`.
    pub fn from_json(body: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(body)
    }

    /// The body of a write ([`post_url`]).
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("a payload always serializes")
    }

    /// This payload with `estim` and `planif` readings added where it holds none. A reading it
    /// already holds is left as it is.
    ///
    /// # Errors
    ///
    /// [`MhoError::Occupied`] when it holds another reading at one of these percentages,
    /// [`MhoError::InvalidPercent`] for a percentage MHO has no key for. Nothing is added then.
    pub fn with_added(&self, estim: &[Reading], planif: &[Reading]) -> Result<Self, MhoError> {
        let mut out = self.clone();
        add(&mut out.estim, estim)?;
        add(&mut out.planif, planif)?;
        Ok(out)
    }

    /// Readings of the attack of `day`, taken on `day`.
    #[must_use]
    pub fn today(&self) -> Vec<Reading> {
        readings(&self.estim)
    }

    /// J+1 readings of the attack of `day + 1`, taken on `day`.
    #[must_use]
    pub fn planner(&self) -> Vec<Reading> {
        readings(&self.planif)
    }
}

/// Days whose payloads hold the readings of the attack of `attack_day`: that day (`estim`) and
/// the day before (`planif`).
#[must_use]
pub fn payload_days(attack_day: i64) -> [i64; 2] {
    [attack_day, attack_day - 1]
}

/// Input for the attack of `attack_day` from the `estim` of that day's payload (`attack`) and the
/// `planif` of the day before (`eve`); either may be missing. Without `estim` readings, it is a
/// J+1 estimate made on `attack_day - 1`.
///
/// # Errors
///
/// [`EstimationError::NoReadings`] when neither payload holds a reading of this attack.
pub fn attack_input(
    attack_day: i64,
    attack: Option<&MhoEstimations>,
    eve: Option<&MhoEstimations>,
    overrides: &InputOverrides,
) -> Result<EstimationInput, EstimationError> {
    let readings = attack.map_or_else(Vec::new, MhoEstimations::today);
    let planner = eve.map_or_else(Vec::new, MhoEstimations::planner);
    fetched_input(attack_day, readings, planner, overrides)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shape of a real response (J17 example, readings trimmed).
    const SAMPLE: &str = r#"{"day":17,
        "estim":{"_0":null,"_29":null,"_33":{"min":3666,"max":4555},"_38":null,
                 "_42":{"min":3712,"max":4507},"_100":{"min":3869,"max":4218}},
        "planif":{"_0":{"min":3460,"max":4640},"_4":{"min":3460,"max":4620},
                  "_100":{"min":3860,"max":4220}}}"#;

    #[test]
    fn test_parses_readings_and_skips_nulls() {
        let est = MhoEstimations::from_json(SAMPLE).unwrap();
        assert_eq!(est.day, 17);
        let today = est.today();
        assert_eq!(today.len(), 3);
        assert_eq!(
            today[0],
            Reading {
                pct: 33,
                min: 3666,
                max: 4555
            }
        );
        assert_eq!(today[2].pct, 100);
        assert_eq!(est.planner().len(), 3);
    }

    /// Payload of `day` with the given `estim` and `planif` readings.
    fn payload(day: i64, estim: &[Reading], planif: &[Reading]) -> MhoEstimations {
        let map = |readings: &[Reading]| {
            readings
                .iter()
                .map(|r| {
                    let value = MhoValue {
                        min: r.min,
                        max: r.max,
                    };
                    (format!("_{}", r.pct), Some(value))
                })
                .collect()
        };
        MhoEstimations {
            day,
            estim: map(estim),
            planif: map(planif),
            extra: serde_json::Map::new(),
        }
    }

    fn reading(pct: u32, min: i64, max: i64) -> Reading {
        Reading { pct, min, max }
    }

    #[test]
    fn test_payload_days() {
        assert_eq!(payload_days(17), [17, 16]);
    }

    #[test]
    fn test_attack_readings_come_from_two_days() {
        // Day 16 showed the J+1 readings of the J17 attack; day 17 its own readings, plus the
        // J+1 readings of the J18 attack, which must not be mixed in.
        let eve = payload(16, &[reading(33, 3000, 3500)], &[reading(0, 3460, 4640)]);
        let attack = payload(17, &[reading(33, 3666, 4555)], &[reading(0, 3900, 5000)]);
        let input =
            attack_input(17, Some(&attack), Some(&eve), &InputOverrides::default()).unwrap();
        assert_eq!((input.day, input.future), (17, false));
        assert_eq!(input.readings, vec![reading(33, 3666, 4555)]);
        assert_eq!(input.planner, vec![reading(0, 3460, 4640)]);
    }

    #[test]
    fn test_future_estimate_uses_the_eve_planner_only() {
        // Estimating tomorrow's attack (J18) on J17: only day 17's J+1 readings exist.
        let today = payload(17, &[reading(33, 3666, 4555)], &[reading(0, 3900, 5000)]);
        let input = attack_input(18, None, Some(&today), &InputOverrides::default()).unwrap();
        assert_eq!(
            (input.day, input.future, input.estimated_day()),
            (17, true, 18)
        );
        assert_eq!(input.readings, vec![reading(0, 3900, 5000)]);
        assert!(input.planner.is_empty());
    }

    #[test]
    fn test_empty_payloads_are_rejected() {
        let body = r#"{"day":18,"estim":{"_0":null,"_100":null},"planif":{"_0":null}}"#;
        let empty = MhoEstimations::from_json(body).unwrap();
        let o = InputOverrides::default();
        assert_eq!(
            attack_input(18, Some(&empty), Some(&empty), &o),
            Err(EstimationError::NoReadings)
        );
        assert_eq!(
            attack_input(18, None, None, &o),
            Err(EstimationError::NoReadings)
        );
    }

    /// The real J17 day (one red soul) rebuilt as MHO payloads still pins seed `0x9e76c676`.
    #[test]
    fn test_real_day_17_from_payloads() {
        let text = include_str!("../tests/data/j17_real_attack_4115_red_soul.txt");
        let parsed = crate::parse::parse_text(text);
        let eve = payload(16, &[], &parsed.planner);
        let attack = payload(17, &parsed.readings, &[]);
        let overrides = InputOverrides {
            red_souls: Some(1),
            ..InputOverrides::default()
        };
        let input = attack_input(17, Some(&attack), Some(&eve), &overrides).unwrap();
        assert!((input.soul_factor - 1.04).abs() < 1e-12);

        let est = crate::estimate(
            &input,
            &crate::EstimConf::default(),
            0x9e76_c676..=0x9e76_c676,
            &std::sync::atomic::AtomicU64::new(0),
        )
        .unwrap();
        assert_eq!(est.seed_count(), 1);
        assert_eq!(est.attack(), (3949, 3971));
    }

    /// A full `EstimationRequestDto`, souls and spa levels included.
    const FULL: &str = r#"{"day":17,
        "estim":{"_0":null,"_33":{"min":3666,"max":4555},"_42":null,"_100":{"min":3869,"max":4218}},
        "planif":{"_0":{"min":3900,"max":5000},"_4":null},
        "estimSouls":{"_33":1,"_100":1},"planifSouls":null,
        "estimSpaLevel":2,"planifSpaLevel":null}"#;

    #[test]
    fn test_payload_survives_the_round_trip() {
        let est = MhoEstimations::from_json(FULL).unwrap();
        assert_eq!(est.extra.len(), 4);
        let sent: serde_json::Value = serde_json::from_str(&est.to_json()).unwrap();
        let read: serde_json::Value = serde_json::from_str(FULL).unwrap();
        assert_eq!(sent, read);
    }

    #[test]
    fn test_with_added_fills_empty_keys_only() {
        let est = MhoEstimations::from_json(FULL).unwrap();
        let added = est
            .with_added(
                // 33 % is already there with the same value; 42 % is null; 46 % is missing.
                &[
                    reading(33, 3666, 4555),
                    reading(42, 3712, 4507),
                    reading(46, 3712, 4494),
                ],
                &[reading(4, 3900, 4980)],
            )
            .unwrap();
        assert_eq!(
            added.today(),
            vec![
                reading(33, 3666, 4555),
                reading(42, 3712, 4507),
                reading(46, 3712, 4494),
                reading(100, 3869, 4218),
            ]
        );
        assert_eq!(
            added.planner(),
            vec![reading(0, 3900, 5000), reading(4, 3900, 4980)]
        );
        assert_eq!((added.day, &added.extra), (est.day, &est.extra));
    }

    #[test]
    fn test_with_added_never_changes_a_reading() {
        let est = MhoEstimations::from_json(FULL).unwrap();
        assert_eq!(
            est.with_added(&[reading(42, 3712, 4507), reading(33, 3666, 4554)], &[]),
            Err(MhoError::Occupied {
                existing: reading(33, 3666, 4555),
                new: reading(33, 3666, 4554)
            })
        );
        assert_eq!(
            est.with_added(&[], &[reading(0, 3900, 4980)]),
            Err(MhoError::Occupied {
                existing: reading(0, 3900, 5000),
                new: reading(0, 3900, 4980)
            })
        );
        assert_eq!(
            est.with_added(&[reading(40, 3700, 4500)], &[]),
            Err(MhoError::InvalidPercent(40))
        );
    }

    #[test]
    fn test_url() {
        assert_eq!(
            estimations_url(18, 12345),
            "https://api.myhordesoptimizer.fr/AttaqueEstimation/Estimations/18?townId=12345"
        );
        assert_eq!(
            post_url(12345),
            "https://api.myhordesoptimizer.fr/AttaqueEstimation/Estimations?townId=12345"
        );
    }
}
