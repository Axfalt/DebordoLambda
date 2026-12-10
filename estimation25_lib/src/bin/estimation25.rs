//! Local CLI of `/estimation25` (see `USAGE`): reads the readings from `MyHordes` Optimizer and
//! Gest'Hordes, or a file / stdin, replays the 2^32 seeds and prints the attack range. With the
//! APIs, it then gives each source the readings it lacks (see [`sync`]).

use estimation25_lib::gh::{self, GhTdg};
use estimation25_lib::mho::{self, MhoEstimations};
use estimation25_lib::parse::{InputOverrides, parse_bool};
use estimation25_lib::reconcile::{Reconciled, reconcile};
use estimation25_lib::sync::{self, Mode, Transport};
use estimation25_lib::{
    EstimConf, Estimate, EstimationError, EstimationInput, Reading, estimate, format_summary,
    parse_text,
};
use serde::Deserialize;
use std::fmt::Display;
use std::io::Read;
use std::ops::RangeInclusive;
use std::process::ExitCode;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

// `concat!` keeps the indentation (a trailing `\` in a string literal would strip it).
const USAGE: &str = concat!(
    "Usage : estimation25 [--api [--userkey CLÉ]] [--town_id ID] [--jour N] [--demain] ",
    "[--sources mho|gh|all] [--sync off|dry|on] ",
    "[--seeds A-B] [--ames N] [--ames-veille N] [--penalite 0.04] [--penalite-veille 0.04] ",
    "[--ames-max 1.2] [RELEVÉS]\n",
    "Source des relevés :\n",
    "  --town_id ID --jour N  MyHordes Optimizer, sans clé MyHordes ",
    "(Pandémonium : ajoutez --ames-max 666)\n",
    "  --api                  MyHordes Optimizer et Gest'Hordes, ville et jour lus via l'API ",
    "MyHordes\n",
    "                         (clé utilisateur : --userkey ou MH_USER_KEY, ",
    "clé d'application : MH_APP_KEY)\n",
    "  sinon                  RELEVÉS, ou l'entrée standard ",
    "(une ligne `33% 2047 - 2749` par citoyen)\n",
    "Avec l'API :\n",
    "  --sources mho|gh|all   sources lues (défaut all ; Gest'Hordes : votre ville, ",
    "le jour en cours)\n",
    "  --gh-key CLÉ           clé pour Gest'Hordes seulement (ou GH_USER_KEY ; défaut : ",
    "la clé utilisateur)\n",
    "  --sync off|dry|on      une fois la seed trouvée, copie les relevés manquants ",
    "d'une source à l'autre\n",
    "                         (défaut dry : simulation ; MHO reste en simulation)",
);

const MH_ME_URL: &str = "https://myhordes.eu/api/x/json/me";
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sources {
    Mho,
    Gh,
    All,
}

impl FromStr for Sources {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_lowercase().as_str() {
            "mho" => Ok(Sources::Mho),
            "gh" | "gesthordes" => Ok(Sources::Gh),
            "all" | "tous" => Ok(Sources::All),
            other => Err(format!("--sources attend mho, gh ou all : {other}")),
        }
    }
}

struct Args {
    overrides: InputOverrides,
    file: Option<String>,
    seeds: RangeInclusive<u32>,
    api: bool,
    user_key: Option<String>,
    /// Key for the Gest'Hordes calls only, when it differs from `user_key`.
    gh_key: Option<String>,
    town_id: Option<i64>,
    sources: Sources,
    sync: Mode,
}

impl Default for Args {
    fn default() -> Self {
        Args {
            overrides: InputOverrides::default(),
            file: None,
            seeds: 0..=u32::MAX,
            api: false,
            user_key: None,
            gh_key: None,
            town_id: None,
            sources: Sources::All,
            sync: Mode::Dry,
        }
    }
}

/// Parses an option value, naming the option in the error.
fn parse_value<T: FromStr>(option: &str, raw: &str) -> Result<T, String>
where
    T::Err: Display,
{
    raw.trim().parse().map_err(|e| format!("{option} : {e}"))
}

fn parse_seed_range(raw: &str) -> Result<RangeInclusive<u32>, String> {
    let (a, b) = raw
        .split_once('-')
        .ok_or_else(|| format!("--seeds attend A-B : {raw}"))?;
    Ok(parse_value("--seeds", a)?..=parse_value("--seeds", b)?)
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} attend une valeur"));
        let o = &mut args.overrides;
        match arg.as_str() {
            "-h" | "--help" => return Err(USAGE.to_string()),
            "--jour" | "--day" => {
                let v = value("--jour")?;
                o.day = Some(parse_value("--jour", v.trim_start_matches(['J', 'j']))?);
            }
            "--demain" | "--j1" => o.future = Some(true),
            "--ames" => o.red_souls = Some(parse_value("--ames", &value("--ames")?)?),
            "--ames-veille" => {
                o.planner_red_souls = Some(parse_value("--ames-veille", &value("--ames-veille")?)?);
            }
            "--penalite" => {
                let v = value("--penalite")?.replace(',', ".");
                o.soul_penalty = Some(parse_value("--penalite", &v)?);
            }
            "--penalite-veille" => {
                let v = value("--penalite-veille")?.replace(',', ".");
                o.planner_soul_penalty = Some(parse_value("--penalite-veille", &v)?);
            }
            "--ames-max" => o.soul_max = Some(parse_value("--ames-max", &value("--ames-max")?)?),
            "--seeds" => args.seeds = parse_seed_range(&value("--seeds")?)?,
            "--api" => args.api = true,
            "--userkey" => args.user_key = Some(value("--userkey")?),
            "--gh-key" => args.gh_key = Some(value("--gh-key")?),
            "--town_id" | "--town-id" => {
                args.town_id = Some(parse_value("--town_id", &value("--town_id")?)?);
            }
            "--sources" => args.sources = value("--sources")?.parse()?,
            "--sync" => args.sync = value("--sync")?.parse()?,
            s if s.starts_with("--demain=") => {
                let v = &s["--demain=".len()..];
                o.future = Some(parse_bool(v).ok_or_else(|| format!("valeur invalide : {s}"))?);
            }
            s if s.starts_with('-') => return Err(format!("option inconnue : {s}\n{USAGE}")),
            s => args.file = Some(s.to_string()),
        }
    }
    Ok(args)
}

/// Seed search with a progress line on stderr; returns the estimate and a footer.
fn run_search(
    input: &EstimationInput,
    seeds: RangeInclusive<u32>,
) -> Result<(Estimate, String), String> {
    let total = u64::from(*seeds.end()) - u64::from(*seeds.start()) + 1;
    let progress = AtomicU64::new(0);
    let done = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            let start = Instant::now();
            while !done.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(500));
                let p = progress.load(Ordering::Relaxed) as f64 / total as f64;
                let secs = start.elapsed().as_secs_f64();
                let eta = if p > 0.0 { secs / p - secs } else { 0.0 };
                eprint!(
                    "\rruns : {:5.1} % ({secs:.0} s, reste ~{eta:.0} s)   ",
                    p * 100.0
                );
            }
            eprintln!();
        });
        let result = estimate(input, &EstimConf::default(), seeds, &progress);
        done.store(true, Ordering::Relaxed);
        result
    });
    let estimate = result.map_err(|e| format!("Erreur : {e}"))?;
    Ok((estimate, format!("{total} runs testées")))
}

fn read_readings(file: Option<&str>) -> Result<String, String> {
    if let Some(path) = file {
        return std::fs::read_to_string(path).map_err(|e| format!("lecture de {path} : {e}"));
    }
    eprintln!("Collez les relevés puis Ctrl-Z/Entrée (Windows) ou Ctrl-D :");
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .map_err(|e| e.to_string())?;
    Ok(buf)
}

/// Town, current day and Pandemonium flag of the user, from the `MyHordes` API.
struct Town {
    id: i64,
    day: i64,
    pandemonium: bool,
    /// The key owner's own town: Gest'Hordes only gives the readings of that one.
    owner: bool,
}

/// Sends `request`, returning the body of a success.
fn send(request: reqwest::blocking::RequestBuilder, what: &str) -> Result<String, String> {
    let response = request
        .send()
        .map_err(|e| format!("{what} injoignable : {e}"))?;
    let status = response.status();
    let body = response
        .text()
        .map_err(|e| format!("{what} : réponse illisible : {e}"))?;
    if status.is_success() {
        Ok(body)
    } else {
        Err(format!("{what} a répondu {status} : {body}"))
    }
}

fn fetch_town(client: &reqwest::blocking::Client, user_key: &str) -> Result<Town, String> {
    #[derive(Deserialize)]
    struct Me {
        map: Option<Map>,
    }
    #[derive(Deserialize)]
    struct Map {
        id: i64,
        days: i64,
        city: Option<City>,
    }
    #[derive(Deserialize)]
    struct City {
        #[serde(default)]
        hard: bool,
    }

    let app_key = std::env::var("MH_APP_KEY")
        .map_err(|_| "--api : clé d'application manquante (variable MH_APP_KEY)".to_string())?;
    let request = client.get(MH_ME_URL).query(&[
        ("userkey", user_key),
        ("appkey", app_key.as_str()),
        ("fields", "map.fields(id,days,city.fields(hard))"),
    ]);
    let body = send(request, "l'API MyHordes")?;
    let me: Me =
        serde_json::from_str(&body).map_err(|e| format!("réponse MyHordes inattendue : {e}"))?;
    let map = me
        .map
        .ok_or("l'API MyHordes ne renvoie aucune ville : êtes-vous incarné ?")?;
    Ok(Town {
        id: map.id,
        day: map.days,
        pandemonium: map.city.is_some_and(|c| c.hard),
        owner: true,
    })
}

/// The calls to `MyHordes` Optimizer (town `town_id`) and Gest'Hordes (with `gh_key`).
struct Http {
    client: reqwest::blocking::Client,
    town_id: i64,
    gh_key: Option<String>,
}

const MHO: &str = "MyHordes Optimizer";
const GH: &str = "Gest'Hordes";

impl Http {
    fn mho(&self, request: reqwest::blocking::RequestBuilder) -> Result<String, String> {
        let (header, origin) = mho::ORIGIN_HEADER;
        send(request.header(header, origin), MHO)
    }

    fn gh(&self, url: String, body: impl FnOnce(&str) -> String) -> Result<String, String> {
        let key = self
            .gh_key
            .as_deref()
            .ok_or("Gest'Hordes : clé utilisateur manquante")?;
        let request = self
            .client
            .post(url)
            .header(gh::SOURCE_HEADER, gh::SOURCE_VALUE)
            .header("Content-Type", "application/json")
            .body(body(key));
        // The error holds GH's answer: never print the key, even if GH echoed it.
        send(request, GH).map_err(|e| e.replace(key, "***"))
    }
}

// The calls block: the futures are ready at once (`sync::run_blocking`).
impl Transport for Http {
    async fn get_mho(&mut self, day: i64) -> Result<String, String> {
        self.mho(self.client.get(mho::estimations_url(day, self.town_id)))
    }

    async fn post_mho(&mut self, body: String) -> Result<(), String> {
        let request = self
            .client
            .post(mho::post_url(self.town_id))
            .header("Content-Type", "application/json")
            .body(body);
        self.mho(request).map(drop)
    }

    async fn read_gh(&mut self) -> Result<String, String> {
        self.gh(gh::read_url(), gh::read_body)
    }

    async fn write_gh(
        &mut self,
        jour: i64,
        tdg: Option<Reading>,
        planif: Option<Reading>,
    ) -> Result<String, String> {
        self.gh(gh::write_url(), |key| {
            gh::write_body(key, jour, tdg, planif)
        })
    }
}

/// What the watchtower showed on `day` according to `MyHordes` Optimizer (`None` before day 1).
fn fetch_estimations(http: &mut Http, day: i64) -> Result<Option<MhoEstimations>, String> {
    if day < 1 {
        return Ok(None);
    }
    let body = sync::run_blocking(http.get_mho(day))?;
    MhoEstimations::from_json(&body)
        .map(Some)
        .map_err(|e| format!("réponse MHO inattendue : {e}"))
}

/// The key owner's watchtower page on Gest'Hordes; never fatal.
fn fetch_gh(http: &mut Http) -> Option<GhTdg> {
    let read = sync::run_blocking(http.read_gh())
        .and_then(|body| gh::read_from_json(&body).map_err(|e| e.to_string()));
    match read {
        Ok(state) => Some(state),
        Err(e) => {
            eprintln!("Gest'Hordes injoignable — relevés MHO seuls : {e}");
            None
        }
    }
}

/// What the end of an `--api` run needs: the diagnosis and the sync.
struct ApiRun {
    rec: Reconciled,
    overrides: InputOverrides,
    http: Http,
}

/// `--api`: readings of the attack from `MyHordes` Optimizer and Gest'Hordes, reconciled.
fn api_input(args: &Args) -> Result<(EstimationInput, ApiRun), String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let user_key = args
        .user_key
        .clone()
        .or_else(|| std::env::var("MH_USER_KEY").ok());

    let town = match (args.town_id, args.overrides.day) {
        (Some(id), Some(day)) => Town {
            id,
            day,
            pandemonium: false,
            owner: false,
        },
        (town_override, day_override) => {
            let user_key = user_key.as_deref().ok_or(
                "clé utilisateur MyHordes manquante (--userkey ou MH_USER_KEY) ; \
                 sans clé, précisez --town_id ID et --jour N",
            )?;
            let town = fetch_town(&client, user_key)?;
            Town {
                id: town_override.unwrap_or(town.id),
                day: day_override.unwrap_or(town.day),
                pandemonium: town.pandemonium,
                owner: town_override.is_none_or(|id| id == town.id),
            }
        }
    };
    let gh_key = args
        .gh_key
        .clone()
        .or_else(|| std::env::var("GH_USER_KEY").ok())
        .or_else(|| user_key.clone());
    let mut http = Http {
        client,
        town_id: town.id,
        gh_key,
    };

    // The attack's readings are `estim` of its day and `planif` (J+1) of the day before.
    let attack_day = town.day + i64::from(args.overrides.future.unwrap_or(false));
    let [attack_payload, eve_payload] = mho::payload_days(attack_day);
    let (attack, eve) = if args.sources == Sources::Gh {
        (None, None)
    } else {
        let attack = fetch_estimations(&mut http, attack_payload)?;
        (attack, fetch_estimations(&mut http, eve_payload)?)
    };
    if args.sources != Sources::Gh {
        eprintln!(
            "MHO : ville {}, attaque du J{attack_day} : {} relevés du J{attack_payload}, {} relevés J+1 du J{eve_payload}{}",
            town.id,
            attack.as_ref().map_or(0, |e| e.today().len()),
            eve.as_ref().map_or(0, |e| e.planner().len()),
            if town.pandemonium {
                " (Pandémonium)"
            } else {
                ""
            }
        );
    }
    let gh_state = match args.sources {
        Sources::Mho => None,
        _ if !town.owner || http.gh_key.is_none() => {
            eprintln!(
                "Gest'Hordes non lu : il ne donne que la ville en cours du joueur de la clé \
                 (--api, sans --town_id)"
            );
            None
        }
        _ => fetch_gh(&mut http),
    };
    if let Some(state) = &gh_state {
        eprintln!(
            "Gest'Hordes : J{}{}, {} relevés, {} relevés J+1 de la veille, {} relevés J+1 pour demain",
            state.jour,
            if state.a_jour { "" } else { " (pas à jour)" },
            state.today().len(),
            state.eve_planner().len(),
            state.planner().len()
        );
    }

    let overrides = args.overrides.clone().for_town(town.pandemonium);
    let rec = reconcile(
        attack_day,
        attack.as_ref(),
        eve.as_ref(),
        gh_state.as_ref(),
        &overrides,
    );
    eprint!("\n{}", rec.table());
    for issue in &rec.issues {
        eprintln!("⚠️ {issue}");
    }
    eprintln!();

    let input = rec.input(&overrides).map_err(|e| match e {
        EstimationError::NoReadings => format!(
            "Erreur : aucun relevé pour la ville {} (attaque du J{attack_day}).",
            town.id
        ),
        e => format!("Erreur : {e}"),
    })?;
    Ok((
        input,
        ApiRun {
            rec,
            overrides,
            http,
        },
    ))
}

/// After the search of an `--api` run: what's wrong if no seed was found, then the sync.
fn finish_api(api: ApiRun, args: &Args, runs: u64) {
    if args.seeds != (0..=u32::MAX) {
        println!("🔄 Synchro désactivée : recherche partielle (--seeds).");
        return;
    }
    let ApiRun {
        rec,
        overrides,
        mut http,
    } = api;
    let diagnosis = rec.diagnose(&overrides, runs, |input| {
        eprintln!("Recherche avec les relevés d'une seule source…");
        run_search(input, 0..=u32::MAX).map_or(0, |(estimate, _)| estimate.seed_count())
    });
    if args.sync == Mode::Off {
        if runs == 0 {
            println!("⚠️ {diagnosis}");
        }
        return;
    }
    let report = sync::run_blocking(sync::sync(&rec, diagnosis, args.sync, &mut http));
    println!("{report}");
}

fn text_input(args: &Args) -> Result<EstimationInput, String> {
    let text = read_readings(args.file.as_deref())?;
    let parsed = parse_text(&text);
    for line in &parsed.ignored {
        eprintln!("ligne ignorée : {line}");
    }
    parsed
        .into_input(&args.overrides)
        .map_err(|e| format!("Erreur : {e}"))
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    // An explicit town is enough to read from MyHordes Optimizer.
    let (input, api) = if args.api || args.town_id.is_some() {
        let (input, api) = api_input(&args)?;
        (input, Some(api))
    } else {
        (text_input(&args)?, None)
    };
    if input.future && !input.planner.is_empty() {
        eprintln!("relevés du planificateur ignorés : ils ne s'ajoutent qu'aux relevés du jour");
    }

    let start = Instant::now();
    let searched = run_search(&input, args.seeds.clone());
    match &searched {
        Ok((estimate, footer)) => {
            println!(
                "{}",
                format_summary(&input, &estimate.observations, estimate.summary())
            );
            println!("-# ⏱️ {footer} en {:.1} s", start.elapsed().as_secs_f64());
        }
        Err(msg) => eprintln!("{msg}"),
    }
    if let Some(api) = api {
        let runs = searched
            .as_ref()
            .map_or(0, |(estimate, _)| estimate.seed_count());
        finish_api(api, &args, runs);
    }
    // The error was already printed.
    searched.map(drop).map_err(|_| String::new())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            if !msg.is_empty() {
                eprintln!("{msg}");
            }
            ExitCode::FAILURE
        }
    }
}
