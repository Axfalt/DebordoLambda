use serde::{Deserialize, Serialize};

pub const MAX_ITERATIONS: u32 = 10_000_000;
pub const MAX_REPARO_TOTAL_WORK: u64 = 20_000_000;
pub const MAX_SEARCH_TOTAL_WORK: u64 = 20_000_000;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CommandOption {
    pub name: String,
    pub value: serde_json::Value,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct SimConfig {
    pub defense: i32,
    pub tdg_min: i32,
    pub tdg_max: i32,
    pub min_def: i32,
    pub nb_drapo: i32,
    pub day: i32,
    pub iterations: u32,
    pub is_reactor_built: bool,
    pub nb_hab: i32,
    pub b_level: Option<i32>,
    pub is_chaos: bool,
    pub is_devastated: bool,
    pub is_complete: bool,
    pub is_interactive: bool,
    pub custom_defenses: Option<String>,
    pub home_bonus: i32,
    #[serde(default)]
    pub veille: i32,
    #[serde(default)]
    pub target_death: Option<f64>,
}

impl SimConfig {
    pub fn from_options(options: &[CommandOption]) -> Self {
        let mut config = SimConfig {
            iterations: 10000,
            day: 1,
            nb_hab: 40,
            ..Default::default()
        };

        for opt in options {
            match opt.name.as_str() {
                "defense" => config.defense = opt.value.as_i64().unwrap_or(0) as i32,
                "tdg_min" => config.tdg_min = opt.value.as_i64().unwrap_or(0) as i32,
                "tdg_max" => config.tdg_max = opt.value.as_i64().unwrap_or(0) as i32,
                "min_def" => config.min_def = opt.value.as_i64().unwrap_or(0) as i32,
                "nb_drapo" => config.nb_drapo = opt.value.as_i64().unwrap_or(0) as i32,
                "day" => config.day = opt.value.as_i64().unwrap_or(1) as i32,
                "iterations" => {
                    config.iterations =
                        (opt.value.as_i64().unwrap_or(10000) as u32).min(MAX_ITERATIONS)
                }
                "reactor" => config.is_reactor_built = opt.value.as_bool().unwrap_or(false),
                "nb_hab" => config.nb_hab = opt.value.as_i64().unwrap_or(40) as i32,
                "b_level" => config.b_level = opt.value.as_i64().map(|v| v as i32),
                "is_chaos" => config.is_chaos = opt.value.as_bool().unwrap_or(false),
                "is_devastated" => config.is_devastated = opt.value.as_bool().unwrap_or(false),
                "complete" => config.is_complete = opt.value.as_bool().unwrap_or(false),
                "interactive" => config.is_interactive = opt.value.as_bool().unwrap_or(false),
                "defenses" => config.custom_defenses = opt.value.as_str().map(|s| s.to_string()),
                "home_bonus" => config.home_bonus = opt.value.as_i64().unwrap_or(0) as i32,
                "risque" => config.target_death = risk_percent_from_value(&opt.value),
                _ => {}
            }
        }

        config
    }

    pub fn tdg_interval(&self) -> (i32, i32) {
        (self.tdg_min, self.tdg_max)
    }
}

pub fn parse_risk_percent(text: &str) -> Option<f64> {
    let number = text.trim().trim_end_matches('%').trim().replace(',', ".");
    let risk = number.parse::<f64>().ok()?;
    (risk.is_finite() && (0.0..100.0).contains(&risk)).then_some(risk)
}

pub fn risk_percent_from_value(value: &serde_json::Value) -> Option<f64> {
    match value {
        serde_json::Value::String(text) => parse_risk_percent(text),
        serde_json::Value::Number(number) => parse_risk_percent(&number.to_string()),
        _ => None,
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SimulationCitizen {
    pub name: String,
    pub defense: i32,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq, Eq)]
pub enum JobType {
    #[default]
    Debordo,
    Reparation,
    Estimation,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct SimulationJob {
    pub token: String,
    pub application_id: String,
    pub config: SimConfig,
    #[serde(default)]
    pub citizens: Vec<SimulationCitizen>,
    #[serde(default)]
    pub job_type: JobType,
    #[serde(default)]
    pub buildings: Vec<reparo_lib::SimBuilding>,
    #[serde(default)]
    pub estimation: Option<EstimationJob>,
    /// Discord URL of a citizen list screenshot: the worker reads it and posts the citizens for
    /// review instead of simulating.
    #[serde(default)]
    pub citizen_screenshot: Option<String>,
    /// `citizens` holds the town's real citizens (from the API), not placeholders.
    #[serde(default)]
    pub citizens_from_api: bool,
}

/// `custom_id` prefix of the "Voir la configuration" button of an `/estimation25` result; the
/// run id follows (its configuration is kept in the run's DynamoDB item).
pub const ESTIMATION_CONFIG_BUTTON: &str = "vconf_est:";

/// `custom_id` prefix of the "Annuler" button of an `/estimation25` waiting message; the run id
/// follows.
pub const ESTIMATION_CANCEL_BUTTON: &str = "cancel_est:";

/// `custom_id` prefix of the "Voir le détail" button of an `/estimation25` result (the
/// MyHordes Optimizer / Gest'Hordes comparison); the run id follows.
pub const ESTIMATION_DETAIL_BUTTON: &str = "detail_est:";

/// Where `/estimation25` reads the watchtower readings from.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub enum EstimationSource {
    /// Readings of `town_id` for the attack of `day` (`day + 1` with `demain`) from MyHordes
    /// Optimizer and, with `gesthordes`, from Gest'Hordes.
    // Called `Mho` before Gest'Hordes: jobs queued during a deploy still decode.
    #[serde(alias = "Mho")]
    Api {
        town_id: i64,
        day: i64,
        pandemonium: bool,
        /// Also read Gest'Hordes: `town_id` is the caller's own town, read with the key they
        /// registered (the worker reads it from DynamoDB: it is never in a job).
        #[serde(default)]
        gesthordes: bool,
    },
    /// Readings pasted in the modal, in the CLI text format.
    Text(String),
}

/// One step of an `/estimation25` run: the plan resolves the readings and fans the 2^32 seeds
/// out to `parts` part jobs; the last part to finish posts the result.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub enum EstimationStage {
    Plan {
        source: EstimationSource,
    },
    Part {
        run_id: String,
        index: u32,
        parts: u32,
        input: estimation25_lib::EstimationInput,
        /// When the plan started this part (ms since the epoch), to log how long it took to run.
        #[serde(default)]
        sent_at_ms: Option<u64>,
        /// What the last part does once the run is complete.
        #[serde(default)]
        purpose: SearchPurpose,
    },
    /// Delayed check: reports the run as failed if it has not posted its result by then (a part
    /// lost to throttling or crashing would otherwise leave the waiting message forever).
    Watchdog {
        run_id: String,
        parts: u32,
    },
    /// Searches the first of `parts` slices without DynamoDB nor Discord: the payload of AWS
    /// Lambda Power Tuning (`power-tuning/`), never sent by the receiver.
    Bench {
        input: estimation25_lib::EstimationInput,
        parts: u32,
    },
}

/// What a search run is for: its last part acts on it.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
pub enum SearchPurpose {
    /// The run's readings: post the result.
    #[default]
    Result,
    /// One source's readings alone, once the reconciled readings of `main_run` matched no seed:
    /// a step of its diagnosis (`estimation25_lib::reconcile::Diagnosis`). MHO is searched
    /// before Gest'Hordes; `mho` is its outcome when `source` is Gest'Hordes.
    Diagnose {
        main_run: String,
        source: estimation25_lib::reconcile::Source,
        mho: Option<bool>,
    },
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct EstimationJob {
    pub overrides: estimation25_lib::parse::InputOverrides,
    pub stage: EstimationStage,
    /// Discord id of the caller, mentioned in the final message so they get notified.
    #[serde(default)]
    pub user_id: Option<String>,
}

/// Options of the `/estimation25` slash command.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct EstimationOptions {
    pub town_id: Option<i64>,
    pub overrides: estimation25_lib::parse::InputOverrides,
    /// Ignore the key registered with `/register-key`.
    pub no_api: bool,
    /// Paste the readings in a modal instead of fetching them.
    pub paste: bool,
}

impl EstimationOptions {
    pub fn from_options(options: &[CommandOption]) -> Self {
        let mut o = EstimationOptions::default();
        let int = |v: &serde_json::Value| v.as_i64();
        let count = |v: &serde_json::Value| v.as_i64().and_then(|n| u32::try_from(n).ok());
        for opt in options {
            let v = &opt.value;
            match opt.name.as_str() {
                "town_id" => o.town_id = int(v),
                "day" => o.overrides.day = int(v),
                "demain" => o.overrides.future = v.as_bool(),
                "ames" => o.overrides.red_souls = count(v),
                "ames_veille" => o.overrides.planner_red_souls = count(v),
                "penalite" => o.overrides.soul_penalty = v.as_f64(),
                "penalite_veille" => o.overrides.planner_soul_penalty = v.as_f64(),
                "ames_max" => o.overrides.soul_max = v.as_f64(),
                "no_api" => o.no_api = v.as_bool().unwrap_or(false),
                "coller" => o.paste = v.as_bool().unwrap_or(false),
                _ => {}
            }
        }
        o
    }
}

pub fn format_conf(config: &SimConfig, citizens: &[SimulationCitizen]) -> String {
    let mut citizens_sorted = citizens.to_vec();
    citizens_sorted.sort_by_key(|a| a.name.to_lowercase());

    let mut config_lines = vec![
        match config.target_death {
            Some(risk) => format!("risque: {}%", risk),
            None => format!("defense: {}", config.defense),
        },
        format!("tdg: {}-{}", config.tdg_min, config.tdg_max),
    ];

    if !config.is_complete {
        config_lines.push(format!("min_def: {}", config.min_def));
    }

    config_lines.extend(vec![
        format!("nb_drapo: {}", config.nb_drapo),
        format!("day: {}", config.day),
        format!("iterations: {}", config.iterations),
        format!("reactor: {}", config.is_reactor_built),
        format!("nb_hab: {}", config.nb_hab),
        format!("chaos: {}", config.is_chaos),
        format!("devastated: {}", config.is_devastated),
    ]);

    if config.is_complete {
        config_lines.push("---".to_string());
        for c in &citizens_sorted {
            config_lines.push(format!("{}: {}", c.name, c.defense));
        }
    }

    config_lines.join("\n")
}

pub fn format_results(
    config: &SimConfig,
    prob: f64,
    elapsed_ms: u128,
    total_runs: u64,
    avg_max_active: Option<f64>,
    citizens: &[SimulationCitizen],
    citizen_percentages: &[f64],
) -> String {
    let mut output = String::new();
    output.push_str("## 🎲 Résultats de la simulation\n\n");
    output.push_str(&format_parameters(config, avg_max_active));

    output.push_str(&format!("💀 **Probabilité de mort: {:.3}%**\n\n", prob));

    if config.is_complete && !citizens.is_empty() {
        output.push_str("**💀 Risque de mort par citoyen (détaillé) :**\n");
        let mut list: Vec<(&SimulationCitizen, f64)> = citizens
            .iter()
            .zip(citizen_percentages.iter().copied())
            .collect();
        list.sort_by_key(|a| a.0.name.to_lowercase());

        for &(citizen, c_prob) in &list {
            output.push_str(&format!(
                "• **{}**: {} 🛡️ — **{:.3}%**\n",
                citizen.name, citizen.defense, c_prob
            ));
        }
        output.push('\n');
    }

    output.push_str(&format!(
        "-# ⏱️ {} simulations en {}ms",
        total_runs, elapsed_ms
    ));

    output
}

pub fn format_defense_search_results(
    config: &SimConfig,
    search: &crate::simulation::DefenseSearch,
    elapsed_ms: u128,
) -> String {
    let mut output = String::new();
    output.push_str("## 🎯 Défense nécessaire\n\n");
    output.push_str(&format_parameters(config, None));

    output.push_str(&format!(
        "🛡️ **Défense requise: {}** (probabilité de mort estimée: {:.3}%)\n\n",
        search.defense, search.prob_at_defense
    ));

    output.push_str(&format!(
        "-# ⏱️ {} simulations en {}ms",
        search.total_runs, elapsed_ms
    ));

    output
}

fn format_parameters(config: &SimConfig, avg_max_active: Option<f64>) -> String {
    let mut output = String::new();
    output.push_str("**Paramètres:**\n");

    let fmt_line =
        |emoji_label: &str, val: i32| -> String { format!("• **{}**: {}\n", emoji_label, val) };

    let tdg_line = format!("• **🔭 TDG**: {} - {}\n", config.tdg_min, config.tdg_max);

    match config.target_death {
        Some(risk) => output.push_str(&format!("• **🎯 Risque visé**: {}%\n", risk)),
        None => output.push_str(&fmt_line("🛡️ Défense", config.defense)),
    }
    output.push_str(&tdg_line);
    output.push_str(&fmt_line("🧑‍🤝‍🧑 Personnes en ville", config.nb_hab));
    if !config.is_complete {
        output.push_str(&fmt_line("🏠 Défense min", config.min_def));
    }
    output.push_str(&fmt_line("📅 Jour", config.day));
    if config.nb_drapo > 0 {
        output.push_str(&fmt_line("🚩 Drapeaux", config.nb_drapo));
    }
    if config.is_reactor_built {
        output.push_str("• **⚛️ Réacteur**: Oui\n");
    }
    if config.is_chaos {
        output.push_str("• **☣️ Chaos**: Oui\n");
    }
    if config.is_devastated {
        output.push_str("• **🏚️ Dévastée**: Oui\n");
    }
    if let Some(avg_active) = avg_max_active {
        output.push_str(&format!(
            "• **🧟 Max zombies actifs (moyenne)**: {:.1}\n",
            avg_active
        ));
    }
    // Always last, regardless of which optional lines above were printed.
    output.push_str(&format!("• **🔁 Itérations**: {}\n", config.iterations));
    output.push('\n');

    output
}

pub fn format_reparo_results(
    config: &SimConfig,
    results: &[(i32, reparo_lib::Statistics)],
    elapsed_ms: u128,
    total_runs: u64,
    buildings: &[reparo_lib::SimBuilding],
) -> String {
    let mut output = String::new();
    output.push_str("## 🔧 Résultats de la simulation de réparation\n\n");
    output.push_str("**Paramètres:**\n");
    output.push_str(&format!("• **🛡️ Défense**: {}\n", config.defense));
    output.push_str(&format!("• **⚔️ Veille**: {}\n", config.veille));
    output.push_str(&format!(
        "• **🔭 TDG**: {} - {}\n",
        config.tdg_min, config.tdg_max
    ));
    output.push_str(&format!(
        "• **🏚️ Bâtiments pris en compte**: {}\n",
        buildings.len()
    ));
    output.push_str(&format!("• **🔁 Itérations**: {}\n", config.iterations));
    output.push('\n');

    if results.is_empty() {
        output.push_str("🔨 **Aucun dégât attendu sur cette plage d'attaque.**\n\n");
    } else {
        let mean_of_means: f64 =
            results.iter().map(|(_, s)| s.mean).sum::<f64>() / results.len() as f64;
        let overall_min = results.iter().map(|(_, s)| s.min).min().unwrap_or(0);
        let overall_max = results.iter().map(|(_, s)| s.max).max().unwrap_or(0);

        output.push_str(&format!(
            "🔨 **Dégâts moyens estimés: {:.1} PV** (min {} – max {})\n\n",
            mean_of_means, overall_min, overall_max
        ));
    }

    output.push_str(&format!(
        "🧱 **Cap d'absorption des bâtiments: {} PV**\n\n",
        reparo_lib::damage_capacity(buildings)
    ));

    output.push_str(&format!(
        "-# ⏱️ {} simulations en {}ms",
        total_runs, elapsed_ms
    ));

    output
}

pub fn format_reparo_conf(config: &SimConfig, buildings: &[reparo_lib::SimBuilding]) -> String {
    let mut buildings_sorted = buildings.to_vec();
    buildings_sorted.sort_by_key(|b| b.name.to_lowercase());

    let mut lines = vec![
        format!("defense: {}", config.defense),
        format!("veille: {}", config.veille),
        format!("tdg: {}-{}", config.tdg_min, config.tdg_max),
        format!("iterations: {}", config.iterations),
        "---".to_string(),
    ];

    for b in &buildings_sorted {
        lines.push(format!("{}: {}/{}", b.name, b.life, b.max_life));
    }

    lines.join("\n")
}

pub fn truncate_for_discord(text: &str, max_length: usize, notice: &str) -> String {
    if text.chars().count() <= max_length {
        return text.to_string();
    }

    let budget = max_length.saturating_sub(notice.chars().count());

    let mut truncated = String::new();
    for line in text.lines() {
        let candidate_len =
            truncated.chars().count() + line.chars().count() + usize::from(!truncated.is_empty());
        if candidate_len > budget {
            break;
        }
        if !truncated.is_empty() {
            truncated.push('\n');
        }
        truncated.push_str(line);
    }
    truncated.push_str(notice);
    truncated
}

fn parse_building_line(line: &str) -> Option<reparo_lib::SimBuilding> {
    let pos = line.rfind(':')?;
    let name = line[..pos].trim();
    let rest = line[pos + 1..].trim();
    let (life_str, max_str) = rest.split_once('/')?;
    let life = life_str.trim().parse::<i32>().ok()?;
    let max_life = max_str.trim().parse::<i32>().ok()?;

    if life >= 0 && max_life > 0 {
        Some(reparo_lib::SimBuilding {
            name: name.to_string(),
            life,
            max_life,
            breakable: true,
            temporary: false,
        })
    } else {
        None
    }
}

pub fn parse_reparo_modal_text(text: &str) -> (SimConfig, Vec<reparo_lib::SimBuilding>) {
    let mut config = SimConfig {
        iterations: 10000,
        ..Default::default()
    };
    let mut buildings = Vec::new();
    let mut in_buildings_section = false;

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        if line == "---" {
            in_buildings_section = true;
            continue;
        }

        if in_buildings_section {
            if let Some(building) = parse_building_line(line) {
                buildings.push(building);
            }
            continue;
        }

        if let Some(pos) = line.find(':') {
            let key = line[..pos].trim().to_lowercase();
            let val = line[pos + 1..].trim();
            match key.as_str() {
                "defense" | "défense" => {
                    if let Ok(v) = val.parse::<i32>() {
                        config.defense = v;
                    }
                }
                "veille" => {
                    if let Ok(v) = val.parse::<i32>() {
                        config.veille = v;
                    }
                }
                "tdg" => {
                    if let Some((mn, mx)) = val.split_once('-') {
                        if let Ok(v) = mn.trim().parse::<i32>() {
                            config.tdg_min = v;
                        }
                        if let Ok(v) = mx.trim().parse::<i32>() {
                            config.tdg_max = v;
                        }
                    }
                }
                "iterations" | "itérations" => {
                    if let Ok(v) = val.parse::<u32>() {
                        config.iterations = v.min(MAX_ITERATIONS);
                    }
                }
                _ => {}
            }
        }
    }

    (config, buildings)
}

pub fn parse_reparo_result_content(content: &str) -> SimConfig {
    let mut config = SimConfig {
        iterations: 10000,
        ..Default::default()
    };

    for line in content.lines() {
        let line = line.trim();

        if line.contains("Défense") && line.contains("•") {
            if let Some(pos) = line.rfind(':')
                && let Ok(v) = line[pos + 1..].trim().parse::<i32>()
            {
                config.defense = v;
            }
        } else if line.contains("Veille") && line.contains("•") {
            if let Some(pos) = line.rfind(':')
                && let Ok(v) = line[pos + 1..].trim().parse::<i32>()
            {
                config.veille = v;
            }
        } else if line.contains("TDG") {
            if let Some(pos) = line.rfind(':') {
                let val_str = line[pos + 1..].trim();
                if let Some(dash_pos) = val_str.find('-') {
                    if let Ok(mn) = val_str[..dash_pos].trim().parse::<i32>() {
                        config.tdg_min = mn;
                    }
                    if let Ok(mx) = val_str[dash_pos + 1..].trim().parse::<i32>() {
                        config.tdg_max = mx;
                    }
                }
            }
        } else if line.contains("Itérations") {
            if let Some(pos) = line.rfind(':')
                && let Ok(v) = line[pos + 1..].trim().parse::<u32>()
            {
                config.iterations = v;
            }
        }
    }

    config
}

pub fn parse_result_message_content(content: &str) -> (SimConfig, Vec<SimulationCitizen>) {
    let mut config = SimConfig {
        iterations: 10000,
        day: 1,
        nb_hab: 40,
        ..Default::default()
    };
    let mut citizens = Vec::new();
    let is_complete = content.contains("Risque de mort par citoyen");
    config.is_complete = is_complete;

    let mut in_citizens_section = false;

    for line in content.lines() {
        let line = line.trim();

        if line.contains("Risque de mort par citoyen") {
            in_citizens_section = true;
            continue;
        }

        if in_citizens_section {
            if line.starts_with("-#") || line.is_empty() {
                in_citizens_section = false;
                continue;
            }
            // Format: • **Name**: 25 🛡️ — **5.000%**
            if line.starts_with("• **")
                && let Some(colon_pos) = line.find(':')
            {
                let name = line[4..colon_pos].trim_matches('*').trim();
                let rest = line[colon_pos + 1..].trim();
                if let Some(def_str) = rest.split_whitespace().next()
                    && let Ok(def) = def_str.parse::<i32>()
                {
                    citizens.push(SimulationCitizen {
                        name: name.to_string(),
                        defense: def,
                    });
                }
            }
        } else {
            if line.contains("Risque visé") {
                if let Some(pos) = line.rfind(':') {
                    config.target_death = parse_risk_percent(&line[pos + 1..]);
                }
            } else if line.contains("Défense min") {
                if let Some(pos) = line.rfind(':')
                    && let Ok(v) = line[pos + 1..].trim().parse::<i32>()
                {
                    config.min_def = v;
                }
            } else if line.contains("Défense") && line.contains("•") {
                if let Some(pos) = line.rfind(':')
                    && let Ok(v) = line[pos + 1..].trim().parse::<i32>()
                {
                    config.defense = v;
                }
            } else if line.contains("TDG") {
                if let Some(pos) = line.rfind(':') {
                    let val_str = line[pos + 1..].trim();
                    if let Some(dash_pos) = val_str.find('-') {
                        if let Ok(mn) = val_str[..dash_pos].trim().parse::<i32>() {
                            config.tdg_min = mn;
                        }
                        if let Ok(mx) = val_str[dash_pos + 1..].trim().parse::<i32>() {
                            config.tdg_max = mx;
                        }
                    }
                }
            } else if line.contains("Personnes en ville") {
                if let Some(pos) = line.rfind(':')
                    && let Ok(v) = line[pos + 1..].trim().parse::<i32>()
                {
                    config.nb_hab = v;
                }
            } else if line.contains("Jour") {
                if let Some(pos) = line.rfind(':')
                    && let Ok(v) = line[pos + 1..].trim().parse::<i32>()
                {
                    config.day = v;
                }
            } else if line.contains("Itérations") {
                if let Some(pos) = line.rfind(':')
                    && let Ok(v) = line[pos + 1..].trim().parse::<u32>()
                {
                    config.iterations = v;
                }
            } else if line.contains("Drapeaux") {
                if let Some(pos) = line.rfind(':')
                    && let Ok(v) = line[pos + 1..].trim().parse::<i32>()
                {
                    config.nb_drapo = v;
                }
            } else if line.contains("Réacteur") {
                config.is_reactor_built = true;
            } else if line.contains("Chaos") {
                config.is_chaos = true;
            } else if line.contains("Dévastée") {
                config.is_devastated = true;
            }
        }
    }

    (config, citizens)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_opt(name: &str, value: serde_json::Value) -> CommandOption {
        CommandOption {
            name: name.to_string(),
            value,
        }
    }

    #[test]
    fn test_simconfig_defaults_when_no_options() {
        let config = SimConfig::from_options(&[]);
        assert_eq!(config.day, 1);
        assert_eq!(config.iterations, 10000);
        assert_eq!(config.defense, 0);
        assert_eq!(config.nb_hab, 40);
        assert!(!config.is_reactor_built);
    }

    #[test]
    fn test_simconfig_parses_all_options() {
        let options = vec![
            make_opt("defense", json!(150)),
            make_opt("tdg_min", json!(50)),
            make_opt("tdg_max", json!(80)),
            make_opt("min_def", json!(30)),
            make_opt("nb_drapo", json!(3)),
            make_opt("day", json!(7)),
            make_opt("iterations", json!(500)),
            make_opt("nb_hab", json!(12)),
            make_opt("reactor", json!(true)),
        ];
        let config = SimConfig::from_options(&options);
        assert_eq!(config.defense, 150);
        assert_eq!(config.tdg_min, 50);
        assert_eq!(config.tdg_max, 80);
        assert_eq!(config.min_def, 30);
        assert_eq!(config.nb_drapo, 3);
        assert_eq!(config.day, 7);
        assert_eq!(config.iterations, 500);
        assert_eq!(config.nb_hab, 12);
        assert!(config.is_reactor_built);
    }

    #[test]
    fn test_simconfig_partial_options_keep_defaults() {
        // Only override day; everything else should use defaults.
        let options = vec![make_opt("day", json!(5))];
        let config = SimConfig::from_options(&options);
        assert_eq!(config.day, 5);
        assert_eq!(config.iterations, 10000);
        assert!(!config.is_reactor_built);
    }

    #[test]
    fn test_simconfig_unknown_option_is_ignored() {
        let options = vec![make_opt("unknown_field", json!(42))];
        let config = SimConfig::from_options(&options);
        // Defaults should be intact
        assert_eq!(config.day, 1);
        assert_eq!(config.iterations, 10000);
    }

    #[test]
    fn test_simconfig_defense() {
        let options = vec![make_opt("defense", json!(150))];
        let config = SimConfig::from_options(&options);
        assert_eq!(config.defense, 150);
    }

    #[test]
    fn test_simconfig_tdg_interval() {
        let options = vec![
            make_opt("tdg_min", json!(50)),
            make_opt("tdg_max", json!(80)),
        ];
        let config = SimConfig::from_options(&options);
        assert_eq!(config.tdg_interval(), (50, 80));
    }

    #[test]
    fn test_simconfig_parses_interactive() {
        let options = vec![make_opt("interactive", json!(true))];
        let config = SimConfig::from_options(&options);
        assert!(config.is_interactive);
    }

    #[test]
    fn test_format_results_visibility_matrix() {
        let config_std = SimConfig {
            defense: 100,
            tdg_min: 50,
            tdg_max: 60,
            min_def: 15,
            home_bonus: 4,
            is_complete: false,
            ..Default::default()
        };
        let res_std = format_results(&config_std, 5.0, 10, 1000, Some(25.0), &[], &[]);
        assert!(res_std.contains("Défense min"));
        assert!(!res_std.contains("Bonus maison"));
        assert!(res_std.contains("Max zombies actifs (moyenne)"));

        let config_comp = SimConfig {
            defense: 100,
            tdg_min: 50,
            tdg_max: 60,
            min_def: 15,
            home_bonus: 4,
            is_complete: true,
            ..Default::default()
        };
        let res_comp = format_results(&config_comp, 5.0, 10, 1000, None, &[], &[]);
        assert!(!res_comp.contains("Défense min"));
        assert!(!res_comp.contains("Bonus maison"));
        assert!(!res_comp.contains("Max zombies actifs (moyenne)"));
    }

    #[test]
    fn test_format_results_iterations_always_last_parameter_line() {
        // With every optional parameter line enabled at once, "Itérations" must still be the
        // last bullet in the **Paramètres:** list, regardless of which combination is active.
        let config = SimConfig {
            defense: 100,
            tdg_min: 50,
            tdg_max: 60,
            min_def: 15,
            nb_drapo: 3,
            is_reactor_built: true,
            is_chaos: true,
            is_devastated: true,
            iterations: 12345,
            ..Default::default()
        };
        let output = format_results(&config, 5.0, 10, 1000, Some(25.0), &[], &[]);

        let iterations_pos = output.find("Itérations").expect("Itérations line missing");
        for label in [
            "Défense min",
            "Drapeaux",
            "Réacteur",
            "Chaos",
            "Dévastée",
            "Max zombies actifs",
        ] {
            let label_pos = output
                .find(label)
                .unwrap_or_else(|| panic!("{label} line missing"));
            assert!(
                iterations_pos > label_pos,
                "Itérations (at {iterations_pos}) should come after {label} (at {label_pos})"
            );
        }

        // Iterations must still appear before the blank line that ends the parameter block.
        let params_end = output
            .find("💀 **Probabilité")
            .expect("probability line missing");
        assert!(iterations_pos < params_end);
    }

    #[test]
    fn test_format_reparo_results_headline_stats() {
        let config = SimConfig {
            defense: 150,
            veille: 35,
            tdg_min: 200,
            tdg_max: 202,
            iterations: 500,
            ..Default::default()
        };
        let results = vec![
            (
                200,
                reparo_lib::Statistics {
                    mean: 10.0,
                    median: 9.0,
                    min: 2,
                    max: 20,
                    q1: 5.0,
                    q3: 15.0,
                },
            ),
            (
                201,
                reparo_lib::Statistics {
                    mean: 20.0,
                    median: 19.0,
                    min: 8,
                    max: 40,
                    q1: 15.0,
                    q3: 25.0,
                },
            ),
        ];
        let buildings: Vec<reparo_lib::SimBuilding> = (0..60)
            .map(|i| reparo_lib::SimBuilding {
                name: format!("Bâtiment {i}"),
                life: 10,
                max_life: 10,
                breakable: true,
                temporary: false,
            })
            .collect();
        let output = format_reparo_results(&config, &results, 42, 1000, &buildings);

        assert!(output.contains("Défense**: 150"));
        assert!(output.contains("Veille**: 35"));
        assert!(output.contains("TDG**: 200 - 202"));
        assert!(output.contains("Bâtiments pris en compte**: 60"));
        assert!(output.contains("Itérations**: 500"));
        assert!(output.contains("Dégâts moyens estimés: 15.0 PV"));
        assert!(output.contains("min 2"));
        assert!(output.contains("max 40"));
        assert!(output.contains("1000 simulations en 42ms"));
        // 60 buildings at 10/10: each absorbs at most ceil(10 * 0.7) = 7.
        assert!(output.contains("Cap d'absorption des bâtiments: 420 PV"));
        assert!(!output.contains("||"));
    }

    #[test]
    fn test_format_reparo_results_empty_results() {
        let config = SimConfig {
            defense: 500,
            tdg_min: 10,
            tdg_max: 20,
            iterations: 500,
            ..Default::default()
        };
        let output = format_reparo_results(&config, &[], 5, 0, &[]);
        assert!(output.contains("Aucun dégât attendu"));
        assert!(output.contains("Cap d'absorption des bâtiments: 0 PV"));
        assert!(!output.contains("||"));
    }

    #[test]
    fn test_parse_reparo_result_content_roundtrip() {
        let config = SimConfig {
            defense: 150,
            veille: 35,
            tdg_min: 200,
            tdg_max: 202,
            iterations: 500,
            ..Default::default()
        };
        let results = vec![(
            200,
            reparo_lib::Statistics {
                mean: 10.0,
                median: 9.0,
                min: 2,
                max: 20,
                q1: 5.0,
                q3: 15.0,
            },
        )];
        let buildings = vec![reparo_lib::SimBuilding {
            name: "Muraille".to_string(),
            life: 6,
            max_life: 25,
            breakable: true,
            temporary: false,
        }];
        let mut content = format_reparo_results(&config, &results, 42, 1000, &buildings);
        content.push_str("\n\n🖼️ **Graphique**: https://quickchart.io/chart/render/example");

        let parsed_config = parse_reparo_result_content(&content);
        assert_eq!(parsed_config.defense, 150);
        assert_eq!(parsed_config.veille, 35);
        assert_eq!(parsed_config.tdg_min, 200);
        assert_eq!(parsed_config.tdg_max, 202);
        assert_eq!(parsed_config.iterations, 500);
    }

    #[test]
    fn test_format_conf_standard_and_complete() {
        let config = SimConfig {
            defense: 150,
            tdg_min: 50,
            tdg_max: 80,
            min_def: 20,
            nb_drapo: 2,
            day: 5,
            iterations: 10000,
            is_reactor_built: false,
            nb_hab: 40,
            is_chaos: false,
            is_devastated: false,
            is_complete: false,
            ..Default::default()
        };
        let conf_std = format_conf(&config, &[]);
        assert!(conf_std.contains("defense: 150"));
        assert!(conf_std.contains("tdg: 50-80"));
        assert!(conf_std.contains("min_def: 20"));
        assert!(conf_std.contains("day: 5"));

        let config_complete = SimConfig {
            is_complete: true,
            ..config
        };
        let citizens = vec![
            SimulationCitizen {
                name: "Bob".to_string(),
                defense: 30,
            },
            SimulationCitizen {
                name: "Alice".to_string(),
                defense: 25,
            },
        ];
        let conf_comp = format_conf(&config_complete, &citizens);
        assert!(!conf_comp.contains("min_def:"));
        assert!(conf_comp.contains("---\nAlice: 25\nBob: 30"));
    }

    #[test]
    fn test_format_reparo_conf_and_parse_roundtrip() {
        let config = SimConfig {
            defense: 150,
            veille: 35,
            tdg_min: 50,
            tdg_max: 80,
            iterations: 5000,
            ..Default::default()
        };
        let buildings = vec![
            reparo_lib::SimBuilding {
                name: "Muraille".to_string(),
                life: 25,
                max_life: 25,
                breakable: true,
                temporary: false,
            },
            reparo_lib::SimBuilding {
                name: "Atelier".to_string(),
                life: 19,
                max_life: 25,
                breakable: true,
                temporary: false,
            },
        ];

        let text = format_reparo_conf(&config, &buildings);
        assert!(text.contains("defense: 150"));
        assert!(text.contains("veille: 35"));
        assert!(text.contains("tdg: 50-80"));
        assert!(text.contains("iterations: 5000"));
        assert!(text.contains("Atelier: 19/25"));
        assert!(text.contains("Muraille: 25/25"));

        let (parsed_config, mut parsed_buildings) = parse_reparo_modal_text(&text);
        assert_eq!(parsed_config.defense, 150);
        assert_eq!(parsed_config.veille, 35);
        assert_eq!(parsed_config.tdg_min, 50);
        assert_eq!(parsed_config.tdg_max, 80);
        assert_eq!(parsed_config.iterations, 5000);

        parsed_buildings.sort_by_key(|b| b.name.clone());
        assert_eq!(parsed_buildings.len(), 2);
        assert_eq!(parsed_buildings[0].name, "Atelier");
        assert_eq!(parsed_buildings[0].life, 19);
        assert_eq!(parsed_buildings[0].max_life, 25);
        assert_eq!(parsed_buildings[1].name, "Muraille");
        assert_eq!(parsed_buildings[1].life, 25);
    }

    #[test]
    fn test_parse_reparo_modal_text_ignores_malformed_building_lines() {
        let text = "defense: 100\nveille: 10\ntdg: 10-20\niterations: 1000\n---\nGoodBuilding: 5/10\nBadLine without slash\nAnother: notanumber/10";
        let (config, buildings) = parse_reparo_modal_text(text);
        assert_eq!(config.defense, 100);
        assert_eq!(config.veille, 10);
        assert_eq!(buildings.len(), 1);
        assert_eq!(buildings[0].name, "GoodBuilding");
    }

    #[test]
    fn test_parse_reparo_modal_text_rejects_negative_or_zero_building_values() {
        let text = "defense: 100\nveille: 10\ntdg: 10-20\niterations: 1000\n---\nNegativeLife: -5/10\nNegativeMax: 10/-5\nZeroMax: 5/0\nValid: 5/10";
        let (_, buildings) = parse_reparo_modal_text(text);
        assert_eq!(buildings.len(), 1);
        assert_eq!(buildings[0].name, "Valid");
    }

    #[test]
    fn test_truncate_for_discord_leaves_short_text_untouched() {
        let text = "defense: 100\ntdg: 10-20\n---\nMuraille: 25/25";
        assert_eq!(truncate_for_discord(text, 4000, "\n… (tronqué)"), text);
    }

    #[test]
    fn test_truncate_for_discord_stays_under_limit_and_keeps_whole_lines() {
        let mut lines = vec!["defense: 100".to_string(), "---".to_string()];
        for i in 0..500 {
            lines.push(format!("Bâtiment numéro {i}: 25/25"));
        }
        let text = lines.join("\n");
        assert!(text.chars().count() > 4000);

        let truncated = truncate_for_discord(&text, 4000, "\n… (tronqué)");
        assert!(truncated.chars().count() <= 4000);
        assert!(truncated.contains("tronqué"));
        // Every kept building line must be a complete, untruncated original line.
        for line in truncated.lines() {
            if line.starts_with("Bâtiment numéro") {
                assert!(text.contains(line));
            }
        }
    }

    #[test]
    fn test_parse_reparo_modal_text_accepts_french_key_aliases() {
        let text = "défense: 150\ntdg: 10-20\nitérations: 500\n---";
        let (config, _) = parse_reparo_modal_text(text);
        assert_eq!(config.defense, 150);
        assert_eq!(config.iterations, 500);
    }

    #[test]
    fn test_parse_reparo_modal_text_defense_and_veille_are_separate_fields() {
        let text = "defense: 1463\nveille: 42\ntdg: 10-20\niterations: 500\n---";
        let (config, _) = parse_reparo_modal_text(text);
        assert_eq!(config.defense, 1463);
        assert_eq!(config.veille, 42);
    }

    #[test]
    fn test_simulation_job_deserializes_without_new_fields() {
        let old_json = serde_json::json!({
            "token": "tok",
            "application_id": "app",
            "config": SimConfig::default(),
            "citizens": []
        });
        let job: SimulationJob = serde_json::from_value(old_json).unwrap();
        assert_eq!(job.job_type, JobType::Debordo);
        assert!(job.buildings.is_empty());
        assert!(job.estimation.is_none());
    }

    #[test]
    fn test_estimation_options_from_command_options() {
        let opts = EstimationOptions::from_options(&[
            make_opt("town_id", serde_json::json!(12345)),
            make_opt("day", serde_json::json!(25)),
            make_opt("demain", serde_json::json!(true)),
            make_opt("ames", serde_json::json!(2)),
            make_opt("ames_veille", serde_json::json!(1)),
            make_opt("penalite", serde_json::json!(0.02)),
            make_opt("penalite_veille", serde_json::json!(0.04)),
            make_opt("ames_max", serde_json::json!(666)),
            make_opt("no_api", serde_json::json!(true)),
            make_opt("coller", serde_json::json!(true)),
        ]);
        assert_eq!(opts.town_id, Some(12345));
        assert!(opts.no_api && opts.paste);
        let o = &opts.overrides;
        assert_eq!((o.day, o.future), (Some(25), Some(true)));
        assert_eq!((o.red_souls, o.planner_red_souls), (Some(2), Some(1)));
        assert_eq!((o.soul_penalty, o.soul_max), (Some(0.02), Some(666.0)));
        assert_eq!(o.planner_soul_penalty, Some(0.04));

        let empty = EstimationOptions::from_options(&[]);
        assert_eq!(empty, EstimationOptions::default());
    }

    #[test]
    fn test_estimation_jobs_roundtrip_through_json() {
        let plan = SimulationJob {
            token: "tok".into(),
            application_id: "app".into(),
            job_type: JobType::Estimation,
            estimation: Some(EstimationJob {
                overrides: estimation25_lib::parse::InputOverrides {
                    red_souls: Some(1),
                    ..Default::default()
                },
                stage: EstimationStage::Plan {
                    source: EstimationSource::Api {
                        town_id: 42,
                        day: 17,
                        pandemonium: true,
                        gesthordes: true,
                    },
                },
                user_id: Some("123".into()),
            }),
            ..Default::default()
        };
        let part = SimulationJob {
            estimation: Some(EstimationJob {
                overrides: Default::default(),
                stage: EstimationStage::Part {
                    run_id: "abc".into(),
                    index: 3,
                    parts: 32,
                    input: estimation25_lib::EstimationInput {
                        day: 17,
                        readings: vec![estimation25_lib::Reading {
                            pct: 33,
                            min: 3666,
                            max: 4555,
                        }],
                        ..Default::default()
                    },
                    sent_at_ms: Some(1_700_000_000_000),
                    purpose: SearchPurpose::Diagnose {
                        main_run: "abc".into(),
                        source: estimation25_lib::reconcile::Source::Gh,
                        mho: Some(true),
                    },
                },
                user_id: Some("123".into()),
            }),
            ..plan.clone()
        };
        let watchdog = SimulationJob {
            estimation: Some(EstimationJob {
                overrides: Default::default(),
                stage: EstimationStage::Watchdog {
                    run_id: "abc".into(),
                    parts: 8,
                },
                user_id: Some("123".into()),
            }),
            ..plan.clone()
        };
        let bench = SimulationJob {
            estimation: Some(EstimationJob {
                overrides: Default::default(),
                stage: EstimationStage::Bench {
                    input: Default::default(),
                    parts: 8,
                },
                user_id: None,
            }),
            ..plan.clone()
        };
        for job in [plan, part, watchdog, bench] {
            let json = serde_json::to_string(&job).unwrap();
            let back: SimulationJob = serde_json::from_str(&json).unwrap();
            assert_eq!(back.job_type, JobType::Estimation);
            assert_eq!(back.estimation, job.estimation);
        }
    }

    /// Jobs queued by the previous version during a deploy.
    #[test]
    fn test_older_estimation_jobs_still_decode() {
        let plan = r#"{"Plan":{"source":{"Mho":{"town_id":42,"day":17,"pandemonium":false}}}}"#;
        let stage: EstimationStage = serde_json::from_str(plan).unwrap();
        assert_eq!(
            stage,
            EstimationStage::Plan {
                source: EstimationSource::Api {
                    town_id: 42,
                    day: 17,
                    pandemonium: false,
                    gesthordes: false,
                }
            }
        );
        // A part job of the previous version: no `purpose`.
        let mut part = serde_json::to_value(EstimationStage::Part {
            run_id: "abc".into(),
            index: 0,
            parts: 2,
            input: Default::default(),
            sent_at_ms: None,
            purpose: SearchPurpose::Diagnose {
                main_run: "x".into(),
                source: estimation25_lib::reconcile::Source::Mho,
                mho: None,
            },
        })
        .unwrap();
        part["Part"].as_object_mut().unwrap().remove("purpose");
        let EstimationStage::Part { purpose, .. } = serde_json::from_value(part).unwrap() else {
            panic!("not a part");
        };
        assert_eq!(purpose, SearchPurpose::Result);
    }

    #[test]
    fn test_parse_result_message_content_roundtrip() {
        let config = SimConfig {
            defense: 200,
            tdg_min: 60,
            tdg_max: 90,
            min_def: 25,
            day: 3,
            iterations: 1000,
            nb_hab: 35,
            is_complete: true,
            ..Default::default()
        };
        let citizens = vec![
            SimulationCitizen {
                name: "Alice".to_string(),
                defense: 30,
            },
            SimulationCitizen {
                name: "Bob".to_string(),
                defense: 25,
            },
        ];
        let percentages = vec![5.0, 10.0];
        let result_text = format_results(&config, 12.5, 42, 1000, None, &citizens, &percentages);

        let (parsed_config, parsed_citizens) = parse_result_message_content(&result_text);
        assert_eq!(parsed_config.defense, 200);
        assert_eq!(parsed_config.tdg_min, 60);
        assert_eq!(parsed_config.tdg_max, 90);
        assert_eq!(parsed_config.nb_hab, 35);
        assert_eq!(parsed_config.day, 3);
        assert_eq!(parsed_config.iterations, 1000);
        assert!(parsed_config.is_complete);
        assert_eq!(parsed_citizens.len(), 2);
        assert_eq!(parsed_citizens[0].name, "Alice");
        assert_eq!(parsed_citizens[0].defense, 30);
        assert_eq!(parsed_citizens[1].name, "Bob");
        assert_eq!(parsed_citizens[1].defense, 25);
    }

    #[test]
    fn test_parse_result_message_content_roundtrips_reactor_chaos_devastated_flags() {
        let config = SimConfig {
            defense: 200,
            tdg_min: 60,
            tdg_max: 90,
            day: 3,
            iterations: 1000,
            nb_hab: 35,
            nb_drapo: 2,
            is_reactor_built: true,
            is_chaos: true,
            is_devastated: true,
            ..Default::default()
        };
        let result_text = format_results(&config, 12.5, 42, 1000, None, &[], &[]);

        let (parsed_config, _) = parse_result_message_content(&result_text);
        assert_eq!(parsed_config.nb_drapo, 2);
        assert!(
            parsed_config.is_reactor_built,
            "reactor flag should survive the round-trip through the results message"
        );
        assert!(parsed_config.is_chaos);
        assert!(parsed_config.is_devastated);
    }

    #[test]
    fn test_parse_result_message_content_defaults_flags_to_false_when_absent() {
        let config = SimConfig {
            defense: 100,
            tdg_min: 50,
            tdg_max: 60,
            day: 1,
            iterations: 100,
            nb_hab: 40,
            ..Default::default()
        };
        let result_text = format_results(&config, 1.0, 1, 100, None, &[], &[]);

        let (parsed_config, _) = parse_result_message_content(&result_text);
        assert_eq!(parsed_config.nb_drapo, 0);
        assert!(!parsed_config.is_reactor_built);
        assert!(!parsed_config.is_chaos);
        assert!(!parsed_config.is_devastated);
    }

    // =========================================================================
    // Target death risk
    // =========================================================================

    #[test]
    fn test_parse_risk_percent_accepts_percentages() {
        assert_eq!(parse_risk_percent("5%"), Some(5.0));
        assert_eq!(parse_risk_percent(" 0,5 % "), Some(0.5));
        assert_eq!(parse_risk_percent("5"), Some(5.0));
        assert_eq!(
            parse_risk_percent("0.05"),
            Some(0.05),
            "a bare number is a percentage"
        );
        assert_eq!(parse_risk_percent("0%"), Some(0.0));
    }

    #[test]
    fn test_parse_risk_percent_rejects_invalid_values() {
        assert_eq!(parse_risk_percent("abc"), None);
        assert_eq!(parse_risk_percent(""), None);
        assert_eq!(parse_risk_percent("-1%"), None);
        assert_eq!(parse_risk_percent("100%"), None);
        assert_eq!(parse_risk_percent("NaN"), None);
    }

    #[test]
    fn test_simconfig_parses_risque_option() {
        let config = SimConfig::from_options(&[make_opt("risque", json!("2,5%"))]);
        assert_eq!(config.target_death, Some(2.5));

        let config = SimConfig::from_options(&[make_opt("risque", json!(7))]);
        assert_eq!(config.target_death, Some(7.0));

        let config = SimConfig::from_options(&[]);
        assert_eq!(config.target_death, None);
    }

    #[test]
    fn test_format_conf_writes_risque_instead_of_defense() {
        let config = SimConfig {
            defense: 1234,
            target_death: Some(2.5),
            ..Default::default()
        };
        let text = format_conf(&config, &[]);
        assert!(text.contains("risque: 2.5%"));
        assert!(!text.contains("defense:"));
    }

    #[test]
    fn test_defense_search_results_roundtrip_target_death() {
        let config = SimConfig {
            tdg_min: 1000,
            tdg_max: 1030,
            min_def: 30,
            day: 12,
            nb_hab: 40,
            iterations: 5000,
            is_reactor_built: true,
            target_death: Some(2.5),
            ..Default::default()
        };
        let search = crate::simulation::DefenseSearch {
            defense: 1180,
            prob_at_defense: 2.41,
            safe_defense: 1250,
            total_runs: 123_456,
        };
        let output = format_defense_search_results(&config, &search, 42);

        assert!(output.contains("🎯 Risque visé**: 2.5%"));
        assert!(output.contains("**Défense requise: 1180**"));
        assert!(output.contains("2.410%"));
        assert!(!output.contains("1250"), "the safe defense is not shown");
        assert!(output.contains("123456 simulations en 42ms"));
        assert!(!output.contains("Probabilité de mort:"));

        let (parsed, _) = parse_result_message_content(&output);
        assert_eq!(parsed.target_death, Some(2.5));
        assert_eq!(
            parsed.defense, 0,
            "result lines must not be read as the defense"
        );
        assert_eq!(parsed.tdg_min, 1000);
        assert_eq!(parsed.tdg_max, 1030);
        assert_eq!(parsed.min_def, 30);
        assert_eq!(parsed.iterations, 5000);
        assert!(parsed.is_reactor_built);
    }

    #[test]
    fn test_simulation_results_have_no_target_death() {
        let config = SimConfig {
            defense: 150,
            tdg_min: 100,
            tdg_max: 120,
            ..Default::default()
        };
        let output = format_results(&config, 1.0, 1, 1, None, &[], &[]);
        let (parsed, _) = parse_result_message_content(&output);
        assert_eq!(parsed.target_death, None);
        assert_eq!(parsed.defense, 150);
    }
}
