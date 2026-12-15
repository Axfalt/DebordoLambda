//! Parsing of pasted watchtower readings (`[b][33%][/b] 2047 - 2749 🧟`) and `key: value` settings,
//! in an optional `Planificateur J17` section (J+1 readings taken on day 17, whose `âmes: N` is
//! that day's) followed by today's readings (`Estimation J18`, or no header).

use crate::engine::{
    AttackMode, DEFAULT_SOUL_MAX, DEFAULT_SOUL_PENALTY, PANDEMONIUM_SOUL_MAX, factors_differ,
    soul_factor,
};
use crate::inference::{EstimationError, EstimationInput, Reading};
use serde::{Deserialize, Serialize};

/// Values given outside the text (command-line options); they take precedence over the text.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InputOverrides {
    pub day: Option<i64>,
    pub future: Option<bool>,
    pub red_souls: Option<u32>,
    pub planner_red_souls: Option<u32>,
    pub soul_penalty: Option<f64>,
    /// Penalty per red soul when the planner (J+1) readings were taken, if it differs from today's.
    pub planner_soul_penalty: Option<f64>,
    pub soul_max: Option<f64>,
    /// The fireworks exploded last night (`fda`).
    #[serde(default)]
    pub fireworks: Option<bool>,
}

impl InputOverrides {
    /// Every red-soul setting made explicit with the value the search uses (defaults filled
    /// in, the eve's settings falling back to today's).
    #[must_use]
    pub fn resolved(&self) -> Self {
        let red_souls = self.red_souls.unwrap_or(0);
        let soul_penalty = self.soul_penalty.unwrap_or(DEFAULT_SOUL_PENALTY);
        InputOverrides {
            red_souls: Some(red_souls),
            planner_red_souls: Some(self.planner_red_souls.unwrap_or(red_souls)),
            soul_penalty: Some(soul_penalty),
            planner_soul_penalty: Some(self.planner_soul_penalty.unwrap_or(soul_penalty)),
            soul_max: Some(self.soul_max.unwrap_or(DEFAULT_SOUL_MAX)),
            ..self.clone()
        }
    }

    /// Pandemonium towns cap the red-soul factor at 666 unless told otherwise.
    #[must_use]
    pub fn for_town(mut self, pandemonium: bool) -> Self {
        if pandemonium {
            self.soul_max.get_or_insert(PANDEMONIUM_SOUL_MAX);
        }
        self
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedText {
    /// Town the readings come from (`town_id: N`): with no reading, they are fetched from
    /// MyHordes Optimizer.
    pub town_id: Option<i64>,
    pub day: Option<i64>,
    pub future: Option<bool>,
    pub readings: Vec<Reading>,
    /// Readings of the `Planificateur` (J+1) section, taken on `planner_day`.
    pub planner: Vec<Reading>,
    pub planner_day: Option<i64>,
    pub red_souls: Option<u32>,
    pub planner_red_souls: Option<u32>,
    pub soul_penalty: Option<f64>,
    pub planner_soul_penalty: Option<f64>,
    pub soul_max: Option<f64>,
    /// `fda: oui`: the fireworks exploded last night.
    pub fireworks: Option<bool>,
    /// Non-empty lines that were neither a reading nor a known key.
    pub ignored: Vec<String>,
    /// Ignored `key: value` lines: most likely a typo that would silently change the search.
    pub unknown_settings: Vec<String>,
}

impl ParsedText {
    /// The text's red-soul and fireworks settings, overridden by `o` (day and J+1 flag excluded).
    #[must_use]
    pub fn settings(&self, o: &InputOverrides) -> InputOverrides {
        InputOverrides {
            day: None,
            future: None,
            red_souls: o.red_souls.or(self.red_souls),
            planner_red_souls: o.planner_red_souls.or(self.planner_red_souls),
            soul_penalty: o.soul_penalty.or(self.soul_penalty),
            planner_soul_penalty: o.planner_soul_penalty.or(self.planner_soul_penalty),
            soul_max: o.soul_max.or(self.soul_max),
            fireworks: o.fireworks.or(self.fireworks),
        }
    }

    /// Builds the inference input; `o` overrides what the text says. A paste holding only a
    /// `Planificateur` section is a J+1 estimate made on `planner_day`.
    ///
    /// # Errors
    ///
    /// [`EstimationError::MissingDay`] when neither the overrides nor the text give a day.
    pub fn into_input(self, o: &InputOverrides) -> Result<EstimationInput, EstimationError> {
        // Only custom private towns (unsupported) change the attack mode.
        let mode = AttackMode::Normal;
        let penalty = o
            .soul_penalty
            .or(self.soul_penalty)
            .unwrap_or(DEFAULT_SOUL_PENALTY);
        let planner_penalty = o
            .planner_soul_penalty
            .or(self.planner_soul_penalty)
            .unwrap_or(penalty);
        let max = o.soul_max.or(self.soul_max).unwrap_or(DEFAULT_SOUL_MAX);
        let factor = |souls: u32| soul_factor(souls, penalty, max);
        let planner_factor = |souls: u32| soul_factor(souls, planner_penalty, max);
        let souls = o.red_souls.or(self.red_souls);
        let planner_souls = o.planner_red_souls.or(self.planner_red_souls).or(souls);
        let fireworks = o.fireworks.or(self.fireworks).unwrap_or(false);

        // Yesterday's J+1 readings estimate today's attack, which last night's fireworks lowered.
        if self.readings.is_empty() && !self.planner.is_empty() {
            // Displayed with the planner day's factor; tonight's attack uses today's.
            let readings_factor = planner_factor(planner_souls.unwrap_or(0));
            let night_factor = factor(souls.or(planner_souls).unwrap_or(0));
            return Ok(EstimationInput {
                day: o
                    .day
                    .or(self.planner_day)
                    .or(self.day)
                    .ok_or(EstimationError::MissingDay)?,
                future: true,
                mode,
                readings: self.planner,
                planner: Vec::new(),
                soul_factor: readings_factor,
                planner_soul_factor: None,
                attack_soul_factor: Some(night_factor)
                    .filter(|&f| factors_differ(f, readings_factor)),
                fireworks,
            });
        }
        let future = o.future.or(self.future).unwrap_or(false);
        if future && fireworks {
            return Err(EstimationError::FireworksFuture);
        }
        let today_factor = factor(souls.unwrap_or(0));
        Ok(EstimationInput {
            day: o
                .day
                .or(self.day)
                .or(self.planner_day.map(|d| d + 1))
                .ok_or(EstimationError::MissingDay)?,
            future,
            mode,
            readings: self.readings,
            planner: self.planner,
            soul_factor: today_factor,
            // Only kept when it differs, so explicit and implicit settings give the same input.
            planner_soul_factor: planner_souls
                .map(planner_factor)
                .filter(|&f| factors_differ(f, today_factor)),
            attack_soul_factor: None,
            fireworks,
        })
    }
}

/// Digit runs of a line, with the byte offset where each one ends.
fn numbers(line: &str) -> Vec<(usize, i64)> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in line
        .char_indices()
        .chain(std::iter::once((line.len(), ' ')))
    {
        match (c.is_ascii_digit(), start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                if let Ok(v) = line[s..i].parse() {
                    out.push((i, v));
                }
                start = None;
            }
            _ => {}
        }
    }
    out
}

fn parse_reading(line: &str) -> Option<Reading> {
    let nums = numbers(line);
    let pct_index = nums
        .iter()
        .position(|&(end, _)| line[end..].trim_start().starts_with('%'))?;
    let pct = u32::try_from(nums[pct_index].1).ok()?;
    match nums[pct_index + 1..] {
        [(_, min), (_, max), ..] => Some(Reading { pct, min, max }),
        _ => None,
    }
}

#[must_use]
pub fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_lowercase().as_str() {
        "oui" | "o" | "yes" | "y" | "true" | "vrai" | "1" => Some(true),
        "non" | "n" | "no" | "false" | "faux" | "0" => Some(false),
        _ => None,
    }
}

/// Setting lines of `overrides` that [`parse_text`] reads back (day and J+1 flag excluded).
#[must_use]
pub fn format_overrides(overrides: &InputOverrides) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if let Some(n) = overrides.red_souls {
        let _ = writeln!(out, "âmes: {n}");
    }
    if let Some(n) = overrides.planner_red_souls {
        let _ = writeln!(out, "âmes veille: {n}");
    }
    if let Some(p) = overrides.soul_penalty {
        let _ = writeln!(out, "pénalité: {p}");
    }
    if let Some(p) = overrides.planner_soul_penalty {
        let _ = writeln!(out, "pénalité veille: {p}");
    }
    if let Some(m) = overrides.soul_max {
        let _ = writeln!(out, "âmes max: {m}");
    }
    if overrides.fireworks == Some(true) {
        out.push_str("fda: oui\n");
    }
    out
}

/// Pasteable text of an input, which [`parse_text`] reads back into the same input (the
/// `/estimation25` "Voir la configuration" button): the town (when the readings came from
/// MyHordes Optimizer), the attack day and every red-soul setting, then the readings.
#[must_use]
pub fn format_input_text(
    input: &EstimationInput,
    settings: &InputOverrides,
    town_id: Option<i64>,
) -> String {
    use std::fmt::Write as _;

    fn section(out: &mut String, title: &str, day: i64, readings: &[Reading]) {
        let _ = writeln!(out, "{title} J{day}");
        for r in readings {
            let _ = writeln!(out, "{}% : {} - {}", r.pct, r.min, r.max);
        }
    }

    let mut out = String::new();
    if let Some(town_id) = town_id {
        let _ = writeln!(out, "town_id: {town_id}");
    }
    let _ = writeln!(out, "jour: {}", input.estimated_day());
    out.push_str(&format_overrides(&InputOverrides {
        fireworks: Some(input.fireworks),
        ..settings.resolved()
    }));
    if input.future {
        section(&mut out, "Planificateur", input.day, &input.readings);
    } else {
        if !input.planner.is_empty() {
            section(&mut out, "Planificateur", input.day - 1, &input.planner);
        }
        section(&mut out, "Estimation", input.day, &input.readings);
    }
    out
}

/// A decimal value, with `.` or `,` as separator.
fn decimal(value: &str) -> Option<f64> {
    value.trim().replace(',', ".").parse().ok()
}

#[must_use]
pub fn parse_text(text: &str) -> ParsedText {
    let mut parsed = ParsedText::default();
    let mut in_planner = false;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.contains('%') {
            match parse_reading(line) {
                Some(reading) if in_planner => parsed.planner.push(reading),
                Some(reading) => parsed.readings.push(reading),
                // `63% : -`: nobody took that reading.
                None if numbers(line).len() == 1 => {}
                None => parsed.ignored.push(line.to_string()),
            }
            continue;
        }

        let lower = line.to_lowercase();
        let first_number = || numbers(line).first().map(|&(_, v)| v);
        if lower.starts_with("planificateur") {
            in_planner = true;
            parsed.planner_day = first_number().or(parsed.planner_day);
            continue;
        }
        if lower.starts_with("estimation") && !line.contains(':') {
            in_planner = false;
            parsed.day = first_number().or(parsed.day);
            continue;
        }

        let recognised = line.split_once([':', '=']).is_some_and(|(key, value)| {
            // `pénalité_veille`, `Pénalité-veille` and `penalite  veille` are the same key.
            let key: String = key
                .to_lowercase()
                .chars()
                .map(|c| match c {
                    'â' => 'a',
                    'é' => 'e',
                    '_' | '-' | '\'' | '’' => ' ',
                    c => c,
                })
                .collect();
            let key = key.split_whitespace().collect::<Vec<_>>().join(" ");
            let count = || {
                numbers(value)
                    .first()
                    .and_then(|&(_, v)| u32::try_from(v).ok())
            };
            match key.as_str() {
                "ames" | "ames rouges" | "red souls" if in_planner => count()
                    .map(|n| parsed.planner_red_souls = Some(n))
                    .is_some(),
                "ames" | "ames rouges" | "red souls" => {
                    count().map(|n| parsed.red_souls = Some(n)).is_some()
                }
                "ames veille" | "ames rouges veille" | "ames planificateur" => count()
                    .map(|n| parsed.planner_red_souls = Some(n))
                    .is_some(),
                "penalite" | "penalite ames" => decimal(value)
                    .map(|p| parsed.soul_penalty = Some(p))
                    .is_some(),
                "penalite veille" | "penalite ames veille" | "penalite planificateur" => {
                    decimal(value)
                        .map(|p| parsed.planner_soul_penalty = Some(p))
                        .is_some()
                }
                "ames max" | "ames rouges max" | "plafond ames" => {
                    decimal(value).map(|m| parsed.soul_max = Some(m)).is_some()
                }
                "town id" | "townid" | "ville" => numbers(value)
                    .first()
                    .map(|&(_, id)| parsed.town_id = Some(id))
                    .is_some(),
                "jour" | "day" | "j" => numbers(value)
                    .first()
                    .map(|&(_, d)| parsed.day = Some(d))
                    .is_some(),
                "demain" | "j+1" | "futur" | "future" => {
                    parse_bool(value).map(|b| parsed.future = Some(b)).is_some()
                }
                "fda" | "feu d artifice" | "feux d artifice" | "fireworks" => {
                    parse_bool(value).map(|b| parsed.fireworks = Some(b)).is_some()
                }
                _ => false,
            }
        });
        if !recognised {
            if line.contains([':', '=']) {
                parsed.unknown_settings.push(line.to_string());
            }
            parsed.ignored.push(line.to_string());
        }
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parses_bbcode_reading_with_emoji() {
        assert_eq!(
            parse_reading("[b][33%][/b] 2047 - 2749 🧟"),
            Some(Reading {
                pct: 33,
                min: 2047,
                max: 2749
            })
        );
    }

    #[test]
    fn test_parses_plain_reading_forms() {
        assert_eq!(
            parse_reading("100% 2089-2361"),
            Some(Reading {
                pct: 100,
                min: 2089,
                max: 2361
            })
        );
        assert_eq!(
            parse_reading("  8 %  :  150 – 210"),
            Some(Reading {
                pct: 8,
                min: 150,
                max: 210
            })
        );
        assert_eq!(parse_reading("33% 2047"), None);
    }

    #[test]
    fn test_parse_text_keys_and_readings() {
        let text = "jour: 14\ndemain: oui\n\n[b][33%][/b] 2047 - 2749 🧟\nblabla\n[b][100%][/b] 2089 - 2361 🧟\n";
        let parsed = parse_text(text);
        assert_eq!(parsed.day, Some(14));
        assert_eq!(parsed.future, Some(true));
        assert_eq!(parsed.readings.len(), 2);
        assert_eq!(parsed.ignored, vec!["blabla".to_string()]);
    }

    const TWO_SECTIONS: &str = "Estimations pour le jour 18
        Attaque J18 calculée : 4197 - 4561
        Planificateur J17
        0% : 4060 - 5340
        63% : -
        100% : 4180 - 4580
        Estimation J18
        0% : -
        33% : 4178 - 5145
        100% : 4197 - 4568
";

    #[test]
    fn test_parse_planner_and_today_sections() {
        let parsed = parse_text(TWO_SECTIONS);
        assert_eq!(parsed.day, Some(18));
        assert_eq!(parsed.planner_day, Some(17));
        assert_eq!(parsed.planner.len(), 2);
        assert_eq!(parsed.readings.len(), 2);
        assert_eq!(
            parsed.ignored,
            vec!["Attaque J18 calculée : 4197 - 4561".to_string()]
        );

        let input = parsed.into_input(&InputOverrides::default()).unwrap();
        assert_eq!((input.day, input.future), (18, false));
        assert_eq!(input.planner.len(), 2);
    }

    #[test]
    fn test_planner_only_paste_is_a_future_estimate() {
        let text = "Planificateur J17
0% : 4060 - 5340
100% : 4180 - 4580
";
        let input = parse_text(text)
            .into_input(&InputOverrides::default())
            .unwrap();
        assert_eq!(
            (input.day, input.future, input.readings.len()),
            (17, true, 2)
        );
        assert_eq!(input.estimated_day(), 18);
    }

    #[test]
    fn test_red_souls_per_section() {
        let text = "Planificateur J16\nâmes: 1\n0% : 3460 - 4640\nEstimation J17\nÂmes rouges : 2\n\
                    33% : 3666 - 4555\npénalité: 0,02\n";
        let parsed = parse_text(text);
        assert_eq!(parsed.planner_red_souls, Some(1));
        assert_eq!(parsed.red_souls, Some(2));
        assert_eq!(parsed.soul_penalty, Some(0.02));
        let input = parsed.into_input(&InputOverrides::default()).unwrap();
        assert!((input.soul_factor - 1.04).abs() < 1e-12);
        assert!((input.planner_soul_factor.unwrap() - 1.02).abs() < 1e-12);
    }

    #[test]
    fn test_eve_penalty_applies_to_the_planner_only() {
        // The level-2 blue soul building was voted on day 17: 0.04 per soul on day 16's J+1
        // readings, 0.02 on day 17's.
        let text = "Planificateur J16\n0% : 3460 - 4640\nEstimation J17\nâmes: 2\n\
                    pénalité: 0,02\npénalité veille: 0,04\n33% : 3666 - 4555\n";
        let parsed = parse_text(text);
        assert_eq!(parsed.planner_soul_penalty, Some(0.04));
        let input = parsed.into_input(&InputOverrides::default()).unwrap();
        assert!((input.soul_factor - 1.04).abs() < 1e-12);
        assert!((input.planner_soul_factor.unwrap() - 1.08).abs() < 1e-12);

        // Without it, both days use the same penalty.
        let input = parse_text(
            "Planificateur J16\n0% : 3460 - 4640\nEstimation J17\nâmes: 2\n\
                                pénalité: 0,02\n33% : 3666 - 4555\n",
        )
        .into_input(&InputOverrides::default())
        .unwrap();
        assert_eq!(input.planner_soul_factor, None);
    }

    #[test]
    fn test_setting_keys_accept_underscores_and_report_typos() {
        let parsed = parse_text(
            "penalité_veille: 0.04\nPénalité-veille = 0,04\npénalité veile: 0.04\n\
             âmes: deux\nTour de guet\n33% : 3666 - 4555\n",
        );
        assert_eq!(parsed.planner_soul_penalty, Some(0.04));
        assert_eq!(
            parsed.unknown_settings,
            vec!["pénalité veile: 0.04".to_string(), "âmes: deux".to_string()]
        );
        // A line without `:` is only ignored.
        assert!(parsed.ignored.contains(&"Tour de guet".to_string()));
    }

    #[test]
    fn test_planner_only_attack_uses_todays_penalty() {
        // Only yesterday's J+1 readings (0.04 per soul then), SPA2 active tonight (0.02).
        let text = "Planificateur J26\nâmes: 1\n8% : 12180 - 14730\n83% : 13140 - 14370\n";
        let overrides = InputOverrides {
            soul_penalty: Some(0.02),
            planner_soul_penalty: Some(0.04),
            ..InputOverrides::default()
        };
        let input = parse_text(text).into_input(&overrides).unwrap();
        assert!(input.future);
        assert!((input.soul_factor - 1.04).abs() < 1e-12);
        assert!((input.night_soul_factor() - 1.02).abs() < 1e-12);

        // Same penalty both days: a single factor.
        let input = parse_text(text)
            .into_input(&InputOverrides::default())
            .unwrap();
        assert_eq!(input.attack_soul_factor, None);
        assert!((input.night_soul_factor() - 1.04).abs() < 1e-12);
    }

    #[test]
    fn test_soul_cap_key() {
        let parsed = parse_text("jour: 25\nâmes: 10\nâmes max: 666\n33% : 9236 - 10804\n");
        assert_eq!(parsed.soul_max, Some(666.0));
        let input = parsed.into_input(&InputOverrides::default()).unwrap();
        // 1 + 0.04 × 10 = 1.4, above the default cap of 1.2 but below 666.
        assert!((input.soul_factor - 1.4).abs() < 1e-12);
    }

    #[test]
    fn test_input_text_roundtrips() {
        let overrides = InputOverrides {
            red_souls: Some(1),
            soul_penalty: Some(0.02),
            planner_soul_penalty: Some(0.04),
            soul_max: Some(666.0),
            ..InputOverrides::default()
        };
        let today = parse_text(TWO_SECTIONS).into_input(&overrides).unwrap();
        let text = format_input_text(&today, &overrides, Some(8084));
        assert!(text.starts_with(
            "town_id: 8084\njour: 18\nâmes: 1\nâmes veille: 1\npénalité: 0.02\n\
             pénalité veille: 0.04\nâmes max: 666\nPlanificateur J17\n"
        ));
        let parsed = parse_text(&text);
        assert_eq!(parsed.town_id, Some(8084));
        assert!(parsed.unknown_settings.is_empty());
        let back = parsed.into_input(&InputOverrides::default()).unwrap();
        assert_eq!(back, today);

        // Defaults are written out too.
        let future = parse_text("Planificateur J17\n0% : 4060 - 5340\n100% : 4180 - 4580\n")
            .into_input(&InputOverrides::default())
            .unwrap();
        let text = format_input_text(&future, &InputOverrides::default(), None);
        assert!(text.starts_with(
            "jour: 18\nâmes: 0\nâmes veille: 0\npénalité: 0.04\npénalité veille: 0.04\n\
             âmes max: 1.2\nPlanificateur J17\n"
        ));
        let back = parse_text(&text)
            .into_input(&InputOverrides::default())
            .unwrap();
        assert_eq!(back, future);
    }

    #[test]
    fn test_day_accepts_j_prefix() {
        assert_eq!(parse_text("jour: J14").day, Some(14));
    }

    #[test]
    fn test_fireworks_keys() {
        for line in ["fda: oui", "Feu d'artifice: oui", "feux_d_artifice = true"] {
            let parsed = parse_text(&format!("{line}\n{TWO_SECTIONS}"));
            assert_eq!(parsed.fireworks, Some(true), "{line}");
            assert!(!parsed.unknown_settings.contains(&line.to_string()), "{line}");
            let input = parsed.into_input(&InputOverrides::default()).unwrap();
            assert!(input.fireworks);
            // Yesterday's J+1 readings were taken before the explosion.
            assert_eq!(input.planner.len(), 2);
            assert!(input.planner_readings().is_empty());
        }
        let input = parse_text(TWO_SECTIONS)
            .into_input(&InputOverrides::default())
            .unwrap();
        assert!(!input.fireworks);
        assert_eq!(input.planner_readings().len(), 2);
    }

    #[test]
    fn test_fireworks_are_refused_for_tomorrow() {
        let text = "jour: 17\ndemain: oui\nfda: oui\n33% : 3666 - 4555\n";
        assert_eq!(
            parse_text(text).into_input(&InputOverrides::default()),
            Err(EstimationError::FireworksFuture)
        );

        // Yesterday's J+1 readings alone estimate today's attack, which the fireworks lowered.
        let text = "fda: oui\nPlanificateur J17\n0% : 4060 - 5340\n";
        let input = parse_text(text)
            .into_input(&InputOverrides::default())
            .unwrap();
        assert!(input.future && input.fireworks);
    }

    #[test]
    fn test_fireworks_roundtrip_through_input_text() {
        let overrides = InputOverrides {
            fireworks: Some(true),
            ..InputOverrides::default()
        };
        let today = parse_text(TWO_SECTIONS).into_input(&overrides).unwrap();
        let text = format_input_text(&today, &InputOverrides::default(), None);
        assert!(text.contains("\nfda: oui\n"));
        let back = parse_text(&text)
            .into_input(&InputOverrides::default())
            .unwrap();
        assert_eq!(back, today);

        assert_eq!(format_overrides(&overrides), "fda: oui\n");
    }
}
