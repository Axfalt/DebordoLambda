//! Worker Lambda - déclenché par SQS, exécute la simulation et envoie le résultat à Discord.

use aws_lambda_events::sqs::SqsEvent;
use aws_sdk_lambda::error::DisplayErrorContext;
use aws_sdk_lambda::primitives::Blob;
use aws_sdk_lambda::types::InvocationType;
use lambda_runtime::{Error, LambdaEvent, service_fn};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::task::JoinSet;
use tokio::time::{Duration, MissedTickBehavior, interval_at, sleep, timeout};
use tracing::{error, info};

use debordo_lib::config::{
    ESTIMATION_CANCEL_BUTTON, ESTIMATION_CONFIG_BUTTON, ESTIMATION_DETAIL_BUTTON, EstimationJob,
    EstimationSource, EstimationStage, JobType, SearchPurpose, SimulationJob, format_conf,
    format_defense_search_results, format_reparo_results, format_results, truncate_for_discord,
};
use debordo_lib::database;
use debordo_lib::discord::api::{
    send_followup, send_followup_with_cancel, send_followup_with_result_buttons,
    send_followup_with_review, send_followup_without_buttons,
};
use debordo_lib::estimation::{ApiReport, HttpTransport, capitalize};
use debordo_lib::quickchart::{build_chart_config, create_chart_url};
use debordo_lib::screenshot::{
    MAX_CAPTURE_BYTES, OcrWord, REVIEW_CITIZENS_BUTTON, capture_for_textract, citizens_from_rows,
    is_discord_cdn_url, parse_citizen_rows, reconcile_with_api, review_message,
};
use debordo_lib::simulation::{
    complete_overflow_probability, overflow_probability, required_defense,
};
use estimation25_lib::mho;
use estimation25_lib::parse::InputOverrides;
use estimation25_lib::reconcile::{self, Diagnosis, Source, SourceCheck};
use estimation25_lib::sync::{self, Mode};
use estimation25_lib::{
    EstimConf, EstimationError, EstimationInput, format_summary, parse_text, seed_slice,
};

const SIMULATION_TIMEOUT_SECS: u64 = 120;
const HTTP_REQUEST_TIMEOUT_SECS: u64 = 30;
const DISCORD_MESSAGE_MAX_LENGTH: usize = 2000;
const TRUNCATED_NOTICE: &str = "\n… (message tronqué, réponse trop longue pour Discord)";
/// One `/estimation25` part must finish within the 300 s Lambda timeout.
const ESTIMATION_TIMEOUT_SECS: u64 = 280;
/// Parallel parts of an `/estimation25` run (`ESTIMATION_PARTS` overrides it), each an
/// asynchronous invocation of this worker: the account's concurrency (or the worker's reserved
/// concurrency) bounds how many run at once, not its SQS trigger.
/// Measured at 2560 MB (`power-tuning/`): 8 parts took 82 s, 64 took 11 s and 128 take 7 s;
/// past 128 the spread between instances eats most of the gain.
const DEFAULT_ESTIMATION_PARTS: u32 = 128;
/// Delay of the watchdog of a run: well past a normal run, within Discord's 15 minutes to edit
/// the interaction reply (and SQS's 900 s maximum delay).
const ESTIMATION_WATCHDOG_SECS: i32 = 600;
const ESTIMATION_SEEDS: u64 = 1 << 32;
/// How often each part reports how many seeds it has searched.
const PROGRESS_REPORT_SECS: u64 = 5;
/// Minimum delay between two edits of the waiting message, across all the parts of a run
/// (well within Discord's rate limit).
const PROGRESS_EDIT_GAP_SECS: u64 = 5;
/// A progress edit slower than this is abandoned, so it cannot land after the next one.
const PROGRESS_EDIT_TIMEOUT_SECS: u64 = 3;
/// The bar moves every edit, the phrase every other one.
const EDITS_PER_PHRASE: u64 = 2;
const PROGRESS_BAR_CELLS: u64 = 10;

const PROGRESS_MESSAGES: [&str; 16] = [
    "⏳ Recompte les zombies avec attention...",
    "⏳ Nettoie la lunette de la tour...",
    "⏳ Demande à Cubique si on sera Top2...",
    "⏳ Ajoute de l'huile de frein dans le réacteur...",
    "⏳ Cherche qui va faire l'os...",
    "⏳ Ooops j'ai compté de travers, boarf c'est pas si grave...",
    "⏳ Planque un VTT sur le puit abandonné...",
    "⏳ Recompte les oignons pour préparer la soupe...",
    "⏳ Recalcule la probabilité de monter une table...",
    "⏳ Recompte le nombre de candidats à la présidentielle de 2027...",
    "⏳ Je prends bien en compte de laisser mourir Fofotre...",
    "⏳ Recompte les graines...",
    "⏳ Oui bah fallait pas oublier une estimation...",
    "⏳ Analyse du ~~sanctuaire~~ zoo en cours...",
    "⏳ Compte les grains de sable pour voir",
    "⏳ Et un peu de vitriole ...",
];

/// Waiting message number `step` of a run, starting at a place taken from its id so consecutive
/// runs do not all open with the same line.
fn progress_message(run_id: &str, step: u64) -> &'static str {
    let offset = run_id
        .get(..8)
        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
        .unwrap_or(0);
    let len = PROGRESS_MESSAGES.len() as u64;
    PROGRESS_MESSAGES[((offset % len + step % len) % len) as usize]
}

fn waiting_message(run_id: &str, step: u64, searched: u64) -> String {
    // Capped at 99 %: the search is only over once the result replaces the message.
    let pct = (searched.min(ESTIMATION_SEEDS) * 100 / ESTIMATION_SEEDS).min(99);
    let full = (pct * PROGRESS_BAR_CELLS / 100) as usize;
    let empty = PROGRESS_BAR_CELLS as usize - full;
    format!(
        "{}\n`{}{}` {pct} %",
        progress_message(run_id, step),
        "▰".repeat(full),
        "▱".repeat(empty)
    )
}

/// Clients shared by every invocation, built once per cold start (cheap to clone).
#[derive(Clone)]
struct Clients {
    http: reqwest::Client,
    sqs: aws_sdk_sqs::Client,
    dynamodb: aws_sdk_dynamodb::Client,
    /// Decrypts the keys registered with `/register-key` (Gest'Hordes).
    ssm: aws_sdk_ssm::Client,
    lambda: aws_sdk_lambda::Client,
    textract: aws_sdk_textract::Client,
    /// Queue of the `/estimation25` watchdogs.
    queue_url: Option<String>,
    /// This worker, which the `/estimation25` parts invoke asynchronously (set by Lambda).
    function_name: Option<String>,
}

fn discord_text(content: &str) -> String {
    truncate_for_discord(content, DISCORD_MESSAGE_MAX_LENGTH, TRUNCATED_NOTICE)
}

async fn handler(event: LambdaEvent<SqsEvent>, clients: &Clients) -> Result<(), Error> {
    for record in event.payload.records {
        let body = match record.body {
            Some(b) => b,
            None => {
                error!("SQS record has no body, skipping");
                continue;
            }
        };

        let job: SimulationJob = match serde_json::from_str(&body) {
            Ok(j) => j,
            Err(e) => {
                error!("Failed to deserialize simulation job: {}", e);
                continue;
            }
        };

        // A failed bench fails the invocation, so Power Tuning does not time it as a success.
        let bench = matches!(
            job.estimation.as_ref().map(|e| &e.stage),
            Some(EstimationStage::Bench { .. })
        );
        match process_job(job, clients).await {
            Err(e) if bench => return Err(e),
            Err(e) => error!("Failed to process simulation job: {}", e),
            Ok(()) => {}
        }
    }
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

async fn process_job(job: SimulationJob, clients: &Clients) -> Result<(), Error> {
    let config = job.config.clone();
    info!("Processing simulation with config: {:?}", config);

    let http_client = &clients.http;
    match job.job_type {
        JobType::Debordo if job.citizen_screenshot.is_some() => {
            process_screenshot_job(job, clients).await
        }
        JobType::Debordo if config.target_death.is_some() => {
            process_defense_search_job(job, config, http_client).await
        }
        JobType::Debordo => process_debordo_job(job, config, http_client).await,
        JobType::Reparation => process_reparo_job(job, config, http_client).await,
        JobType::Estimation => process_estimation_job(job, clients).await,
    }
}

/// Downloads the capture from Discord's CDN, stopping as soon as it exceeds the limit.
async fn download_capture(url: &str, http_client: &reqwest::Client) -> Result<Vec<u8>, Error> {
    if !is_discord_cdn_url(url) {
        return Err("capture URL outside of Discord's CDN".into());
    }
    let mut response = http_client.get(url).send().await?.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() as u64 > MAX_CAPTURE_BYTES {
            return Err("capture larger than the limit".into());
        }
    }
    Ok(bytes)
}

/// The words Textract finds on the image.
async fn detect_words(
    image: Vec<u8>,
    textract: &aws_sdk_textract::Client,
) -> Result<Vec<OcrWord>, Error> {
    let document = aws_sdk_textract::types::Document::builder()
        .bytes(aws_sdk_textract::primitives::Blob::new(image))
        .build();
    let response = textract
        .detect_document_text()
        .document(document)
        .send()
        .await
        .map_err(|e| Error::from(aws_sdk_textract::error::DisplayErrorContext(e).to_string()))?;

    Ok(response
        .blocks()
        .iter()
        .filter(|b| b.block_type() == Some(&aws_sdk_textract::types::BlockType::Word))
        .filter_map(|b| {
            let bounding_box = b.geometry()?.bounding_box()?;
            Some(OcrWord {
                text: b.text()?.to_string(),
                left: bounding_box.left(),
                top: bounding_box.top(),
                width: bounding_box.width(),
                height: bounding_box.height(),
                confidence: b.confidence()?,
            })
        })
        .collect())
}

/// Reads the citizens on the capture and posts them for review: the "Simuler" button opens the
/// usual modal, so nothing is simulated before the user has seen what was read.
async fn process_screenshot_job(job: SimulationJob, clients: &Clients) -> Result<(), Error> {
    let http_client = &clients.http;
    let url = job.citizen_screenshot.as_deref().unwrap_or_default();

    let read = async {
        let capture = download_capture(url, http_client).await?;
        let image = match capture_for_textract(capture) {
            Ok(image) => image,
            Err(reason) => {
                error!("Unusable citizen list capture: {}", reason);
                return Ok(None);
            }
        };
        detect_words(image, &clients.textract).await.map(Some)
    }
    .await;
    let words = match read {
        Ok(Some(words)) => words,
        Ok(None) => {
            let content =
                "❌ Format d'image non pris en charge. Envoyez une capture PNG, JPEG ou WebP.";
            send_followup_without_buttons(http_client, &job.application_id, &job.token, content)
                .await?;
            return Ok(());
        }
        Err(e) => {
            error!("Failed to read the citizen list capture: {}", e);
            let content = "❌ Lecture de la capture impossible. Réessayez, ou saisissez les défenses dans le formulaire de `/debordo-complete`.";
            send_followup_without_buttons(http_client, &job.application_id, &job.token, content)
                .await?;
            return Ok(());
        }
    };

    let capture = parse_citizen_rows(&words);
    info!(
        "Capture read: {} word(s), {} citizen row(s)",
        words.len(),
        capture.rows.len()
    );
    if capture.rows.is_empty() {
        let content = "❌ Aucun citoyen trouvé sur la capture. Envoyez une capture de la liste des citoyens, avec la colonne **Déf.**";
        send_followup_without_buttons(http_client, &job.application_id, &job.token, content)
            .await?;
        return Ok(());
    }

    let citizens = if job.citizens_from_api {
        reconcile_with_api(&capture, &job.citizens)
    } else {
        citizens_from_rows(&capture)
    };
    let mut config = job.config.clone();
    config.nb_hab = citizens.citizens.len() as i32;
    let conf = format_conf(&config, &citizens.citizens);

    // "Simuler depuis la capture" has no options: without a key, nothing has set these values yet.
    let mut warnings = citizens.warnings;
    if config.tdg_max <= 0 {
        warnings.insert(
            0,
            "Sans clé API : renseignez `defense` et `tdg` dans le formulaire.".to_string(),
        );
    }

    match review_message(citizens.citizens.len(), &conf, &warnings) {
        Some(content) => {
            send_followup_with_review(
                http_client,
                &job.application_id,
                &job.token,
                &content,
                REVIEW_CITIZENS_BUTTON,
            )
            .await?;
        }
        None => {
            let content = "❌ Trop de texte lu sur la capture. Envoyez une capture de la liste des citoyens seule.";
            send_followup_without_buttons(http_client, &job.application_id, &job.token, content)
                .await?;
        }
    }
    Ok(())
}

async fn process_debordo_job(
    job: SimulationJob,
    config: debordo_lib::config::SimConfig,
    http_client: &reqwest::Client,
) -> Result<(), Error> {
    let citizens = job.citizens.clone();
    let is_complete = config.is_complete;
    let sim_config = config.clone();

    let start = Instant::now();
    let result = timeout(
        Duration::from_secs(SIMULATION_TIMEOUT_SECS),
        tokio::task::spawn_blocking(move || {
            if is_complete {
                let (prob, total_runs, citizen_percentages, avg_max_active) =
                    complete_overflow_probability(&sim_config, &citizens);
                (prob, total_runs, citizen_percentages, avg_max_active)
            } else {
                let (prob, total_runs, avg_max_active) = overflow_probability(&sim_config);
                (prob, total_runs, Vec::new(), avg_max_active)
            }
        }),
    )
    .await;

    let content = match result {
        Err(_elapsed) => {
            error!("Simulation timed out after {}s", SIMULATION_TIMEOUT_SECS);
            "⏱️ La simulation a expiré. Essayez avec moins de points ou d'itérations.".to_string()
        }
        Ok(Err(e)) => {
            error!("Simulation panicked: {}", e);
            "❌ La simulation a échoué. Veuillez réessayer.".to_string()
        }
        Ok(Ok((prob, total_runs, citizen_percentages, avg_max_active))) => format_results(
            &config,
            prob,
            start.elapsed().as_millis(),
            total_runs,
            avg_max_active,
            &job.citizens,
            &citizen_percentages,
        ),
    };

    send_followup(http_client, &job.application_id, &job.token, &content).await?;

    info!("Simulation results sent to Discord");
    Ok(())
}

async fn process_defense_search_job(
    job: SimulationJob,
    config: debordo_lib::config::SimConfig,
    http_client: &reqwest::Client,
) -> Result<(), Error> {
    let citizens = job.citizens.clone();
    let sim_config = config.clone();
    let target = config.target_death.unwrap_or(0.0);

    let start = Instant::now();
    let result = timeout(
        Duration::from_secs(SIMULATION_TIMEOUT_SECS),
        tokio::task::spawn_blocking(move || required_defense(&sim_config, &citizens, target)),
    )
    .await;

    let content = match result {
        Err(_elapsed) => {
            error!(
                "Defense search timed out after {}s",
                SIMULATION_TIMEOUT_SECS
            );
            "⏱️ La recherche de défense a expiré. Essayez avec moins d'itérations ou une plage TDG plus étroite.".to_string()
        }
        Ok(Err(e)) => {
            error!("Defense search panicked: {}", e);
            "❌ La simulation a échoué. Veuillez réessayer.".to_string()
        }
        Ok(Ok(search)) => {
            format_defense_search_results(&config, &search, start.elapsed().as_millis())
        }
    };

    send_followup(http_client, &job.application_id, &job.token, &content).await?;

    info!("Defense search results sent to Discord");
    Ok(())
}

async fn process_reparo_job(
    job: SimulationJob,
    config: debordo_lib::config::SimConfig,
    http_client: &reqwest::Client,
) -> Result<(), Error> {
    let buildings = job.buildings.clone();
    let buildings_for_display = buildings.clone();
    let total_defense = config.defense;
    let watch_def = config.veille;
    let tdg_interval = config.tdg_interval();
    let iterations = config.iterations;

    let start = Instant::now();
    let result = timeout(
        Duration::from_secs(SIMULATION_TIMEOUT_SECS),
        tokio::task::spawn_blocking(move || {
            reparo_lib::calculate_reparation_probabilities(
                total_defense,
                watch_def,
                tdg_interval,
                iterations,
                &buildings,
            )
        }),
    )
    .await;

    let content = match result {
        Err(_elapsed) => {
            error!(
                "Reparo simulation timed out after {}s",
                SIMULATION_TIMEOUT_SECS
            );
            "⏱️ La simulation a expiré. Essayez avec moins d'itérations ou une plage TDG plus étroite.".to_string()
        }
        Ok(Err(e)) => {
            error!("Reparo simulation panicked: {}", e);
            "❌ La simulation a échoué. Veuillez réessayer.".to_string()
        }
        Ok(Ok(results)) if results.is_empty() => {
            "❌ Aucun résultat : vérifiez que tdg_min <= tdg_max.".to_string()
        }
        Ok(Ok(results)) => {
            let ran_count = results
                .iter()
                .filter(|(attack, _)| {
                    reparo_lib::damage_pool(*attack, total_defense, watch_def) > 0
                })
                .count() as u64;
            let total_runs = ran_count * iterations as u64;

            let mut content = format_reparo_results(
                &config,
                &results,
                start.elapsed().as_millis(),
                total_runs,
                &buildings_for_display,
            );
            let chart_config = build_chart_config(&results);
            match create_chart_url(http_client, &chart_config).await {
                Ok(url) => {
                    content.push_str(&format!("\n\n🖼️ **Graphique**: {url}"));
                }
                Err(e) => {
                    error!("Failed to create QuickChart chart: {}", e);
                    content.push_str("\n-# ⚠️ Graphique indisponible.");
                }
            }

            content
        }
    };

    let content = discord_text(&content);

    send_followup(http_client, &job.application_id, &job.token, &content).await?;

    info!("Reparo simulation results sent to Discord");
    Ok(())
}

// /estimation25: the plan job resolves the readings and fans the 2^32 seeds out to part jobs;
// each part searches its slice and records it in DynamoDB; the last one posts the result.

fn estimation_parts() -> u32 {
    std::env::var("ESTIMATION_PARTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_ESTIMATION_PARTS)
        .clamp(1, 256)
}

/// Replaces the deferred message with `content`, removing the "Annuler" button of a waiting
/// message.
async fn reply(job: &SimulationJob, clients: &Clients, content: &str) -> Result<(), Error> {
    let content = discord_text(content);
    send_followup_without_buttons(&clients.http, &job.application_id, &job.token, &content).await?;
    Ok(())
}

/// Discord id of the user who ran `/estimation25`.
fn caller(job: &SimulationJob) -> Option<String> {
    job.estimation.as_ref().and_then(|e| e.user_id.clone())
}

/// A follow-up job of the same interaction, caller and overrides.
fn estimation_job(job: &SimulationJob, stage: EstimationStage) -> SimulationJob {
    SimulationJob {
        token: job.token.clone(),
        application_id: job.application_id.clone(),
        job_type: JobType::Estimation,
        estimation: Some(EstimationJob {
            overrides: job
                .estimation
                .as_ref()
                .map(|e| e.overrides.clone())
                .unwrap_or_default(),
            stage,
            user_id: caller(job),
        }),
        ..Default::default()
    }
}

fn cancel_button_id(run_id: &str) -> String {
    format!("{ESTIMATION_CANCEL_BUTTON}{run_id}")
}

fn config_button_id(run_id: &str) -> String {
    format!("{ESTIMATION_CONFIG_BUTTON}{run_id}")
}

fn detail_button_id(run_id: &str) -> String {
    format!("{ESTIMATION_DETAIL_BUTTON}{run_id}")
}

/// Buttons of a result: "Voir la configuration" of run `run_id` and, with `detail`, "Voir le
/// détail" (the comparison of the sources).
#[derive(Clone, Copy)]
struct ResultButtons<'a> {
    run_id: &'a str,
    detail: bool,
}

/// Final outcome of a run (result or failure), edited into the waiting message: it stays under
/// the command that started the run. An edit notifies no mention, so the caller is not pinged.
/// `buttons` are those of a result (none for a failure).
async fn deliver(
    job: &SimulationJob,
    clients: &Clients,
    content: &str,
    buttons: Option<ResultButtons<'_>>,
) -> Result<(), Error> {
    match buttons {
        Some(ResultButtons { run_id, detail }) => {
            let content = discord_text(content);
            let detail_id = detail.then(|| detail_button_id(run_id));
            send_followup_with_result_buttons(
                &clients.http,
                &job.application_id,
                &job.token,
                &content,
                &config_button_id(run_id),
                detail_id.as_deref(),
            )
            .await?;
            Ok(())
        }
        None => reply(job, clients, content).await,
    }
}

/// Failure of a part: reported once per run. The part claims the run first, so the other parts
/// (failing the same way, or finishing later) and the watchdog stay silent.
async fn deliver_failure(
    job: &SimulationJob,
    clients: &Clients,
    run_id: &str,
    content: &str,
) -> Result<(), Error> {
    match database::claim_estimation_run(run_id, &clients.dynamodb).await {
        Ok(Some(_)) => deliver(job, clients, content, None).await,
        Ok(None) => {
            info!("Run {} already reported, not posting: {}", run_id, content);
            Ok(())
        }
        Err(e) => {
            // Better a duplicate than a run left on its waiting message.
            error!("Could not claim run {} to report a failure: {}", run_id, e);
            deliver(job, clients, content, None).await
        }
    }
}

async fn process_estimation_job(job: SimulationJob, clients: &Clients) -> Result<(), Error> {
    let Some(estimation) = job.estimation.clone() else {
        error!("Estimation job without estimation payload, skipping");
        return Ok(());
    };
    match estimation.stage {
        EstimationStage::Plan { source } => {
            plan_estimation(&job, source, &estimation.overrides, clients).await
        }
        EstimationStage::Part {
            run_id,
            index,
            parts,
            input,
            sent_at_ms,
            purpose,
        } => {
            if let Some(sent) = sent_at_ms {
                info!(
                    "Estimation part {}/{} of {} waited {} ms to start",
                    index + 1,
                    parts,
                    run_id,
                    now_ms().saturating_sub(sent)
                );
            }
            let part = Part {
                run_id: &run_id,
                index,
                parts,
                purpose: &purpose,
            };
            run_estimation_part(&job, part, input, clients).await
        }
        EstimationStage::Watchdog { run_id, parts } => {
            check_estimation_run(&job, &run_id, parts, clients).await
        }
        EstimationStage::Bench { input, parts } => run_estimation_bench(input, parts).await,
    }
}

/// Searches the first of `parts` slices like a part would, without DynamoDB nor Discord: the
/// duration of the invocation is what AWS Lambda Power Tuning measures.
async fn run_estimation_bench(input: EstimationInput, parts: u32) -> Result<(), Error> {
    let Some(slice) = seed_slice(0, parts) else {
        return Err(format!("Bench slice out of range for {parts} parts").into());
    };
    let start = Instant::now();
    let slice_len = u64::from(slice.end() - slice.start()) + 1;
    let cancel = Arc::new(AtomicBool::new(false));
    let search_cancel = Arc::clone(&cancel);
    let search = tokio::task::spawn_blocking(move || {
        estimation25_lib::search_seeds(
            &input,
            &EstimConf::default(),
            slice,
            &AtomicU64::new(0),
            &search_cancel,
        )
    });
    let matches = match timeout(Duration::from_secs(ESTIMATION_TIMEOUT_SECS), search).await {
        Ok(Ok(Ok(matches))) => matches,
        Ok(Ok(Err(e))) => return Err(format!("Estimation bench failed: {e}").into()),
        Ok(Err(e)) => return Err(format!("Estimation bench panicked: {e}").into()),
        Err(_) => {
            cancel.store(true, Ordering::Relaxed);
            return Err("Estimation bench timed out".into());
        }
    };
    info!(
        "Estimation bench: {} window(s), {} seeds (1/{} of the space) in {:.1} s on {} thread(s)",
        matches.len(),
        slice_len,
        parts.max(1),
        start.elapsed().as_secs_f64(),
        rayon::current_num_threads()
    );
    Ok(())
}

/// Watchdog: if the run has not posted its result yet, it never will (a part was lost or
/// failed): replace the waiting message with an error.
async fn check_estimation_run(
    job: &SimulationJob,
    run_id: &str,
    parts: u32,
    clients: &Clients,
) -> Result<(), Error> {
    let Some(done) = database::claim_estimation_run(run_id, &clients.dynamodb).await? else {
        return Ok(());
    };
    error!(
        "Estimation run {} incomplete after {} s: {}/{} parts done",
        run_id, ESTIMATION_WATCHDOG_SECS, done, parts
    );
    deliver(
        job,
        clients,
        "⏱️ La recherche n'a pas abouti. Veuillez réessayer.",
        None,
    )
    .await
}

/// Readings of the run (pasted text, or MyHordes Optimizer and Gest'Hordes reconciled), their
/// pasteable text (kept for the result's "Voir la configuration" button) and, from the APIs,
/// the report of the sources.
async fn resolve_readings(
    job: &SimulationJob,
    source: EstimationSource,
    overrides: &InputOverrides,
    clients: &Clients,
) -> Result<(EstimationInput, String, Option<ApiReport>), String> {
    let (town_id, day, pandemonium, gesthordes) = match source {
        EstimationSource::Text(text) => {
            let parsed = parse_text(&text);
            let (settings, town_id) = (parsed.settings(overrides), parsed.town_id);
            let input = parsed
                .into_input(overrides)
                .map_err(|e| format!("❌ Erreur : {e}"))?;
            let config = estimation25_lib::parse::format_input_text(&input, &settings, town_id);
            return Ok((input, config, None));
        }
        EstimationSource::Api {
            town_id,
            day,
            pandemonium,
            gesthordes,
        } => (town_id, day, pandemonium, gesthordes),
    };

    // The key is read here, never carried by a job.
    let user = caller(job).filter(|_| gesthordes);
    let (user_key, sync_mode) = match &user {
        Some(user) => tokio::join!(
            database::get_user_key(user, &clients.dynamodb, &clients.ssm),
            database::get_sync_mode(user, &clients.dynamodb)
        ),
        None => (Ok(None), Ok(None)),
    };
    let user_key = user_key.unwrap_or_else(|e| {
        error!(
            "Could not read the key of the caller for Gest'Hordes: {}",
            e
        );
        None
    });
    let sync_mode = sync_mode
        .unwrap_or_else(|e| {
            error!("Could not read the sync mode of the caller: {}", e);
            None
        })
        .and_then(|mode| mode.parse().ok())
        .unwrap_or_default();

    let attack_day = day + i64::from(overrides.future.unwrap_or(false));
    let [attack_payload, eve_payload] = mho::payload_days(attack_day);
    let transport = HttpTransport {
        http: &clients.http,
        town_id,
        user_key,
    };
    let read_gh = async {
        if gesthordes {
            Some(transport.gh_state().await)
        } else {
            None
        }
    };
    let (attack, eve, gh) = tokio::join!(
        transport.mho_payload(attack_payload),
        transport.mho_payload(eve_payload),
        read_gh
    );
    let mho = attack.and_then(|attack| eve.map(|eve| (attack, eve)));
    let (attack, eve, gh, unread) = match (mho, gh) {
        (Ok((attack, eve)), None) => (attack, eve, None, None),
        (Ok((attack, eve)), Some(Ok(gh))) => (attack, eve, Some(gh), None),
        (Ok((attack, eve)), Some(Err(e))) => {
            info!("Gest'Hordes unread for town {}: {}", town_id, e);
            (attack, eve, None, Some((Source::Gh, e)))
        }
        (Err(e), Some(Ok(gh))) => {
            info!("MyHordes Optimizer unread for town {}: {}", town_id, e);
            (None, None, Some(gh), Some((Source::Mho, e)))
        }
        (Err(e), _) => return Err(format!("❌ {}.", capitalize(&e))),
    };

    let overrides = overrides.clone().for_town(pandemonium);
    let reconciled = reconcile::reconcile(
        attack_day,
        attack.as_ref(),
        eve.as_ref(),
        gh.as_ref(),
        &overrides,
    );
    let input = reconciled.input(&overrides).map_err(|e| match e {
        EstimationError::NoReadings if gesthordes => format!(
            "❌ Ni MyHordes Optimizer ni Gest'Hordes n'ont de relevé pour la ville {town_id} (attaque du J{attack_day})."
        ),
        EstimationError::NoReadings => format!(
            "❌ MyHordes Optimizer n'a aucun relevé pour la ville {town_id} (attaque du J{attack_day})."
        ),
        e => format!("❌ Erreur : {e}"),
    })?;
    let config = estimation25_lib::parse::format_input_text(&input, &overrides, Some(town_id));
    let report = ApiReport {
        town_id,
        overrides,
        reconciled,
        gesthordes,
        unread,
        sync: sync_mode,
    };
    Ok((input, config, Some(report)))
}

async fn plan_estimation(
    job: &SimulationJob,
    source: EstimationSource,
    overrides: &InputOverrides,
    clients: &Clients,
) -> Result<(), Error> {
    let (input, config, report) = match resolve_readings(job, source, overrides, clients).await {
        Ok(resolved) => resolved,
        Err(message) => return reply(job, clients, &message).await,
    };
    if let Err(e) = estimation25_lib::check_input(&input, &EstimConf::default()) {
        return reply(job, clients, &format!("❌ Erreur : {e}")).await;
    }
    if clients.queue_url.is_none() || clients.function_name.is_none() {
        error!(
            "SQS_QUEUE_URL or AWS_LAMBDA_FUNCTION_NAME is not set on the worker: cannot fan \
             /estimation25 out"
        );
        return reply(
            job,
            clients,
            "❌ La recherche n'est pas configurée sur ce serveur.",
        )
        .await;
    }

    let parts = estimation_parts();
    let run_id = database::estimation_run_id(&job.token);
    match database::create_estimation_run(
        &run_id,
        parts,
        &config,
        caller(job).as_deref(),
        &clients.dynamodb,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            // Redelivered plan job: the run is already going (or done); leave it alone.
            info!(
                "Estimation run {} already exists, skipping duplicate plan",
                run_id
            );
            return Ok(());
        }
        Err(e) => {
            error!("Failed to create estimation run {}: {}", run_id, e);
            return reply(
                job,
                clients,
                "❌ La recherche n'a pas pu démarrer. Réessayez.",
            )
            .await;
        }
    }
    if let Some(report) = &report {
        // Without it, the result only lacks the comparison of the sources.
        let stored = database::put_estimation_report(
            &run_id,
            &serde_json::to_string(report)?,
            &clients.dynamodb,
        )
        .await;
        if let Err(e) = stored {
            error!("Failed to store the report of run {}: {}", run_id, e);
        }
    }
    send_followup_with_cancel(
        &clients.http,
        &job.application_id,
        &job.token,
        &waiting_message(&run_id, 0, 0),
        &cancel_button_id(&run_id),
    )
    .await?;
    fan_out(job, clients, &run_id, parts, input, SearchPurpose::Result).await
}

/// Starts the `parts` part jobs of run `run_id` (already created) and its watchdog.
async fn fan_out(
    job: &SimulationJob,
    clients: &Clients,
    run_id: &str,
    parts: u32,
    input: EstimationInput,
    purpose: SearchPurpose,
) -> Result<(), Error> {
    let (Some(queue_url), Some(function_name)) = (
        clients.queue_url.as_deref(),
        clients.function_name.as_deref(),
    ) else {
        return deliver_failure(
            job,
            clients,
            run_id,
            "❌ La recherche n'est pas configurée sur ce serveur.",
        )
        .await;
    };

    // The parts invoke this worker asynchronously instead of going through SQS: its trigger adds
    // pollers a few per second, so the last parts of a 16-part run waited ~14 s to start.
    let sent_at_ms = now_ms();
    let mut invokes = JoinSet::new();
    for index in 0..parts {
        let part = estimation_job(
            job,
            EstimationStage::Part {
                run_id: run_id.to_string(),
                index,
                parts,
                input: input.clone(),
                sent_at_ms: Some(sent_at_ms),
                purpose: purpose.clone(),
            },
        );
        // Same shape as an SQS event, so `handler` takes both.
        let event = serde_json::json!({ "Records": [{ "body": serde_json::to_string(&part)? }] });
        let invoke = clients
            .lambda
            .invoke()
            .function_name(function_name)
            .invocation_type(InvocationType::Event)
            .payload(Blob::new(serde_json::to_vec(&event)?));
        invokes.spawn(async move { (index, invoke.send().await) });
    }
    let mut started = true;
    while let Some(joined) = invokes.join_next().await {
        match joined {
            Ok((_, Ok(_))) => {}
            Ok((index, Err(e))) => {
                error!(
                    "Invoke of part {} of run {} failed: {}",
                    index,
                    run_id,
                    DisplayErrorContext(&e)
                );
                started = false;
            }
            Err(e) => {
                error!("Invoke task of run {} failed: {}", run_id, e);
                started = false;
            }
        }
    }
    if !started {
        // Claims the run, so the parts already started cancel at their first progress check.
        return deliver_failure(
            job,
            clients,
            run_id,
            "❌ La recherche n'a pas pu démarrer. Réessayez.",
        )
        .await;
    }
    info!("Estimation run {} fanned out to {} parts", run_id, parts);

    // Delayed check, so a lost or failed part cannot leave the waiting message forever.
    let watchdog = estimation_job(
        job,
        EstimationStage::Watchdog {
            run_id: run_id.to_string(),
            parts,
        },
    );
    if let Err(e) = clients
        .sqs
        .send_message()
        .queue_url(queue_url)
        .message_body(serde_json::to_string(&watchdog)?)
        .delay_seconds(ESTIMATION_WATCHDOG_SECS)
        .send()
        .await
    {
        error!("Failed to schedule the watchdog of run {}: {}", run_id, e);
    }
    Ok(())
}

/// Which part of which run a part job searches.
#[derive(Clone, Copy)]
struct Part<'a> {
    run_id: &'a str,
    index: u32,
    parts: u32,
    purpose: &'a SearchPurpose,
}

async fn run_estimation_part(
    job: &SimulationJob,
    part: Part<'_>,
    input: EstimationInput,
    clients: &Clients,
) -> Result<(), Error> {
    let Part {
        run_id,
        index,
        parts,
        purpose,
    } = part;
    let Some(slice) = seed_slice(index, parts) else {
        error!("Part {} out of range for {} parts", index, parts);
        return Ok(());
    };

    let start = Instant::now();
    let slice_len = u64::from(slice.end() - slice.start()) + 1;
    let progress = Arc::new(AtomicU64::new(0));
    // Set on timeout, or once the run no longer needs this part: the blocking search would
    // otherwise keep burning the CPU of this (frozen, then reused) Lambda instance.
    let cancel = Arc::new(AtomicBool::new(false));
    let search_input = input.clone();
    let (search_progress, search_cancel) = (Arc::clone(&progress), Arc::clone(&cancel));
    let search = tokio::task::spawn_blocking(move || {
        let conf = EstimConf::default();
        let matches = estimation25_lib::search_seeds(
            &search_input,
            &conf,
            slice,
            &search_progress,
            &search_cancel,
        )?;
        // Only the summary is stored: a loose search finds thousands of windows per part.
        let windows = matches.len();
        estimation25_lib::summarize(&search_input, &conf, matches).map(|s| (windows, s))
    });
    let deadline = sleep(Duration::from_secs(ESTIMATION_TIMEOUT_SECS));
    tokio::pin!(search, deadline);
    let period = Duration::from_secs(PROGRESS_REPORT_SECS);
    // The parts' reports are spread over the period, as they all write the same run item: 128
    // simultaneous first reports got the run's writes throttled. Part 0 still reports at once.
    let offset = period.mul_f64(f64::from(index) / f64::from(parts.max(1)));
    let mut ticks = interval_at(tokio::time::Instant::now() + offset, period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Progress is reported from this task, between polls of the search: an edit is always
    // finished before the part is recorded, hence before the result can be posted.
    let mut live = true;
    let searched = loop {
        tokio::select! {
            joined = &mut search => break Some(joined),
            () = &mut deadline => break None,
            _ = ticks.tick(), if live => {
                let searched = progress.load(Ordering::Relaxed);
                live = show_progress(job, clients, part, searched).await;
                if !live {
                    // The run was reported (result, failure or cancelled by its caller) or
                    // this part was already recorded by an earlier delivery: the rest of the
                    // search is useless.
                    info!("Part {} of run {} no longer needed, cancelling", index, run_id);
                    cancel.store(true, Ordering::Relaxed);
                }
            }
        }
    };
    let (windows, summary) = match searched {
        Some(Ok(Ok(searched))) => searched,
        Some(Ok(Err(EstimationError::Cancelled))) => return Ok(()),
        Some(Ok(Err(e))) => {
            return deliver_failure(job, clients, run_id, &format!("❌ Erreur : {e}")).await;
        }
        Some(Err(e)) => {
            error!("Estimation part {} of {} panicked: {}", index, run_id, e);
            return deliver_failure(
                job,
                clients,
                run_id,
                "❌ La recherche a échoué. Veuillez réessayer.",
            )
            .await;
        }
        None => {
            cancel.store(true, Ordering::Relaxed);
            error!("Estimation part {} of {} timed out", index, run_id);
            return deliver_failure(
                job,
                clients,
                run_id,
                "⏱️ La recherche a expiré. Veuillez réessayer.",
            )
            .await;
        }
    };
    info!(
        "Estimation part {}/{} of {}: {} window(s), summary {:?}, in {:.1} s",
        index + 1,
        parts,
        run_id,
        windows,
        summary,
        start.elapsed().as_secs_f64()
    );

    let done = match database::record_estimation_part(
        run_id,
        index,
        slice_len,
        summary,
        &clients.dynamodb,
    )
    .await
    {
        Ok(Some(done)) => done,
        Ok(None) => return Ok(()),
        Err(e) => {
            error!("Failed to record part {} of run {}: {}", index, run_id, e);
            return deliver_failure(
                job,
                clients,
                run_id,
                "❌ La recherche a échoué (enregistrement impossible). Veuillez réessayer.",
            )
            .await;
        }
    };
    match purpose {
        SearchPurpose::Result => finish_run(job, clients, run_id, &input, done).await,
        SearchPurpose::Diagnose {
            main_run,
            source,
            mho,
        } => {
            let found = done.summary.is_some_and(|s| s.seeds > 0);
            info!(
                "Diagnosis of run {}: {} readings alone {} seeds",
                main_run,
                source,
                if found { "find" } else { "find no" }
            );
            let Some((report, started_at)) = load_report(main_run, clients).await else {
                return interrupted_diagnosis(job, clients, main_run).await;
            };
            let diagnosis = DiagnosisRun {
                main_run,
                report: &report,
                started_at,
            };
            match source {
                Source::Mho => diagnosis.check_gh(job, clients, Some(found)).await,
                Source::Gh => {
                    let verdict = Diagnosis::new(0, *mho, Some(found));
                    diagnosis.post(job, clients, verdict).await
                }
            }
        }
    }
}

/// The diagnosis of `main_run` could not go on: says only that no seed matched.
async fn interrupted_diagnosis(
    job: &SimulationJob,
    clients: &Clients,
    main_run: &str,
) -> Result<(), Error> {
    let content = "❌ Aucune seed ne reproduit ces relevés (vérification des sources interrompue).";
    let buttons = ResultButtons {
        run_id: main_run,
        detail: true,
    };
    deliver(job, clients, content, Some(buttons)).await
}

/// The report of run `run_id` and when it started, `None` when it has none (pasted readings)
/// or it can't be read.
async fn load_report(run_id: &str, clients: &Clients) -> Option<(ApiReport, u64)> {
    let stored = match database::get_estimation_report(run_id, &clients.dynamodb).await {
        Ok(stored) => stored?,
        Err(e) => {
            error!("Failed to read the report of run {}: {}", run_id, e);
            return None;
        }
    };
    match serde_json::from_str(&stored.json) {
        Ok(report) => Some((report, stored.started_at)),
        Err(e) => {
            error!("Unreadable report of run {}: {}", run_id, e);
            None
        }
    }
}

/// The run is complete: posts its result, with the comparison of the sources and the sync, or
/// starts the diagnosis when the readings of two sources matched no seed.
async fn finish_run(
    job: &SimulationJob,
    clients: &Clients,
    run_id: &str,
    input: &EstimationInput,
    done: database::CompletedRun,
) -> Result<(), Error> {
    let report = load_report(run_id, clients).await;
    let runs = done.summary.map_or(0, |s| s.seeds);
    if runs == 0
        && let Some((report, started_at)) = &report
        && report.compared()
    {
        let diagnosis = DiagnosisRun {
            main_run: run_id,
            report,
            started_at: *started_at,
        };
        return diagnosis.start(job, clients).await;
    }

    let estimate = done
        .summary
        .ok_or(EstimationError::Inconsistent)
        .and_then(|summary| Ok((estimation25_lib::observations(input)?, summary)));
    let (summary, observations) = match estimate {
        Ok((observations, summary)) => (summary, observations),
        Err(e) => {
            // What was read, and the issues, explain the failure.
            let mut content = format!("❌ Erreur : {e}");
            if let Some((report, _)) = &report {
                let sources = report.sources_section();
                if !sources.is_empty() {
                    content.push('\n');
                    content.push_str(&sources);
                }
            }
            return deliver(job, clients, &content, None).await;
        }
    };
    let mut content = format!(
        "{}\n-# ⏱️ {ESTIMATION_SEEDS} runs testées en {} s",
        format_summary(input, &observations, summary),
        database::seconds_since(done.started_at)
    );
    let report = report.map(|(report, _)| report);
    if let Some(report) = &report {
        let sources = report.sources_section();
        if !sources.is_empty() {
            content.push('\n');
            content.push_str(&sources);
        }
        if report.compared() {
            let synced = run_sync(job, clients, report, runs).await;
            if let Some(section) = report.sync_section(&synced) {
                content.push('\n');
                content.push_str(&section);
            }
        }
    }
    let buttons = ResultButtons {
        run_id,
        detail: report.as_ref().is_some_and(ApiReport::compared),
    };
    deliver(job, clients, &content, Some(buttons)).await?;
    info!("Estimation run {} result sent to Discord", run_id);
    Ok(())
}

/// Gives each source the readings it lacks, if the caller's mode allows it and the `runs`
/// compatible runs solve the seed. The caller's key is read only for a write to Gest'Hordes.
async fn run_sync(
    job: &SimulationJob,
    clients: &Clients,
    report: &ApiReport,
    runs: u64,
) -> sync::SyncReport {
    let diagnosis = Diagnosis::new(runs, None, None);
    let writes_gh = report.sync == Mode::On
        && diagnosis.allows_sync()
        && !report.reconciled.sync.to_gh.is_empty();
    let user_key = match caller(job).filter(|_| writes_gh) {
        Some(user) => database::get_user_key(&user, &clients.dynamodb, &clients.ssm)
            .await
            .unwrap_or_else(|e| {
                error!("Could not read the key of the caller for the sync: {}", e);
                None
            }),
        None => None,
    };
    let mut transport = HttpTransport {
        http: &clients.http,
        town_id: report.town_id,
        user_key,
    };
    let synced = sync::sync(&report.reconciled, diagnosis, report.sync, &mut transport).await;
    info!("Sync of town {}: {:?}", report.town_id, synced);
    synced
}

/// The diagnosis of run `main_run`, whose reconciled readings matched no seed: each source's
/// readings are searched alone, when they could tell something (`SourceCheck`), MHO first, each
/// search a run of its own; the last one posts the verdict.
struct DiagnosisRun<'a> {
    main_run: &'a str,
    report: &'a ApiReport,
    started_at: u64,
}

impl DiagnosisRun<'_> {
    fn check(&self, source: Source) -> SourceCheck {
        self.report
            .reconciled
            .source_check(source, &self.report.overrides)
    }

    async fn start(&self, job: &SimulationJob, clients: &Clients) -> Result<(), Error> {
        match self.check(Source::Mho) {
            SourceCheck::Search(input) => self.search(job, clients, Source::Mho, None, input).await,
            // Not searched: the outcome is known.
            check => self.check_gh(job, clients, check.outcome(|_| false)).await,
        }
    }

    /// Next step once MHO's outcome is known.
    async fn check_gh(
        &self,
        job: &SimulationJob,
        clients: &Clients,
        mho: Option<bool>,
    ) -> Result<(), Error> {
        match self.check(Source::Gh) {
            SourceCheck::Search(input) => self.search(job, clients, Source::Gh, mho, input).await,
            check => {
                let verdict = Diagnosis::new(0, mho, check.outcome(|_| false));
                self.post(job, clients, verdict).await
            }
        }
    }

    async fn search(
        &self,
        job: &SimulationJob,
        clients: &Clients,
        source: Source,
        mho: Option<bool>,
        input: EstimationInput,
    ) -> Result<(), Error> {
        let suffix = match source {
            Source::Mho => "mho",
            Source::Gh => "gh",
        };
        let run_id = format!("{}-{suffix}", self.main_run);
        let parts = estimation_parts();
        match database::create_estimation_run(
            &run_id,
            parts,
            "",
            caller(job).as_deref(),
            &clients.dynamodb,
        )
        .await
        {
            Ok(true) => {}
            // Redelivered: the search is already going.
            Ok(false) => return Ok(()),
            Err(e) => {
                error!("Failed to create diagnosis run {}: {}", run_id, e);
                return interrupted_diagnosis(job, clients, self.main_run).await;
            }
        }
        info!(
            "Run {} matched no seed: searching {} readings alone ({})",
            self.main_run, source, run_id
        );
        let purpose = SearchPurpose::Diagnose {
            main_run: self.main_run.to_string(),
            source,
            mho,
        };
        send_followup_with_cancel(
            &clients.http,
            &job.application_id,
            &job.token,
            &format!(
                "{}{}",
                waiting_header(&purpose),
                waiting_message(&run_id, 0, 0)
            ),
            &cancel_button_id(&run_id),
        )
        .await?;
        fan_out(job, clients, &run_id, parts, input, purpose).await
    }

    async fn post(
        &self,
        job: &SimulationJob,
        clients: &Clients,
        verdict: Diagnosis,
    ) -> Result<(), Error> {
        info!("Diagnosis of run {}: {:?}", self.main_run, verdict);
        let content = format!(
            "{}\n-# ⏱️ {} s",
            self.report.diagnosis_message(verdict),
            database::seconds_since(self.started_at)
        );
        let buttons = ResultButtons {
            run_id: self.main_run,
            detail: true,
        };
        deliver(job, clients, &content, Some(buttons)).await
    }
}

/// First line of the waiting message of a run that is not the main search.
fn waiting_header(purpose: &SearchPurpose) -> String {
    match purpose {
        SearchPurpose::Result => String::new(),
        SearchPurpose::Diagnose { source, .. } => {
            format!(
                "🔎 Aucune seed avec tous les relevés : recherche avec ceux de {source} seuls\n"
            )
        }
    }
}

/// Reports the seeds part `index` has searched and, when it is this part's turn, edits the
/// waiting message with the run's progress. Returns `false` once the waiting message must no
/// longer be touched (result posted, or this part already recorded by an earlier delivery).
async fn show_progress(
    job: &SimulationJob,
    clients: &Clients,
    part: Part<'_>,
    searched: u64,
) -> bool {
    let Part {
        run_id,
        index,
        purpose,
        ..
    } = part;
    let reported = database::report_estimation_progress(
        run_id,
        index,
        searched,
        PROGRESS_EDIT_GAP_SECS,
        &clients.dynamodb,
    )
    .await;
    let progress = match reported {
        Ok(Some(progress)) => progress,
        Ok(None) => return false,
        Err(e) => {
            info!("Progress report of part {} failed: {}", index, e);
            return true;
        }
    };
    if let Some(edit) = progress.edit {
        let step = edit.div_ceil(EDITS_PER_PHRASE);
        let content = format!(
            "{}{}",
            waiting_header(purpose),
            waiting_message(run_id, step, progress.searched)
        );
        // A late edit would land after the next one and show an older total.
        let edited = timeout(
            Duration::from_secs(PROGRESS_EDIT_TIMEOUT_SECS),
            send_followup(&clients.http, &job.application_id, &job.token, &content),
        )
        .await;
        match edited {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => info!("Progress update of part {} skipped: {}", index, e),
            Err(_) => info!("Progress update of part {} timed out", index),
        }
    }
    true
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    // INFO unless RUST_LOG says otherwise (`from_default_env` alone keeps only errors).
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::builder()
                .with_default_directive(tracing::level_filters::LevelFilter::INFO.into())
                .from_env_lossy(),
        )
        .init();

    let aws_config = aws_config::load_from_env().await;
    let clients = Clients {
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(HTTP_REQUEST_TIMEOUT_SECS))
            .build()
            .expect("failed to build reqwest client"),
        sqs: aws_sdk_sqs::Client::new(&aws_config),
        dynamodb: aws_sdk_dynamodb::Client::new(&aws_config),
        ssm: aws_sdk_ssm::Client::new(&aws_config),
        lambda: aws_sdk_lambda::Client::new(&aws_config),
        textract: aws_sdk_textract::Client::new(&aws_config),
        queue_url: std::env::var("SQS_QUEUE_URL").ok(),
        function_name: std::env::var("AWS_LAMBDA_FUNCTION_NAME").ok(),
    };
    info!("Starting DebordoLambda Worker");
    lambda_runtime::run(service_fn(move |event| {
        let clients = clients.clone();
        async move { handler(event, &clients).await }
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Power Tuning payloads (`power-tuning/`): one `Bench` job each, over the j15 fixture.
    const POWER_TUNING_PAYLOADS: [(&str, u32); 2] = [
        (include_str!("../power-tuning/payload.json"), 8),
        (include_str!("../power-tuning/payload-p64.json"), 64),
    ];

    fn bench_job(parts: u32) -> SimulationJob {
        let text = include_str!("../estimation25_lib/tests/data/j15_real_attack_2587.txt");
        let input = parse_text(text)
            .into_input(&InputOverrides::default())
            .unwrap();
        SimulationJob {
            job_type: JobType::Estimation,
            estimation: Some(EstimationJob {
                overrides: InputOverrides::default(),
                stage: EstimationStage::Bench { input, parts },
                user_id: None,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn test_power_tuning_payloads_are_bench_jobs_of_the_fixture() {
        for (payload, parts) in POWER_TUNING_PAYLOADS {
            let event: SqsEvent = serde_json::from_str(payload).unwrap();
            assert_eq!(event.records.len(), 1);
            let body = event.records[0].body.as_deref().unwrap();
            let job: SimulationJob = serde_json::from_str(body).unwrap();
            assert_eq!(job.job_type, JobType::Estimation);
            assert_eq!(job.estimation, bench_job(parts).estimation, "{parts} parts");
        }
    }

    #[test]
    #[ignore = "writes power-tuning/*.json"]
    fn generate_power_tuning_payloads() {
        for (name, parts) in [("payload.json", 8), ("payload-p64.json", 64)] {
            let body = serde_json::to_string(&bench_job(parts)).unwrap();
            let event = serde_json::json!({ "Records": [{ "body": body }] });
            std::fs::write(
                format!("power-tuning/{name}"),
                serde_json::to_string_pretty(&event).unwrap() + "\n",
            )
            .unwrap();
        }
    }

    #[test]
    fn test_progress_message_rotates_from_the_run_offset() {
        let run_id = database::estimation_run_id("interaction-token");
        let first = progress_message(&run_id, 0);
        assert!(PROGRESS_MESSAGES.contains(&first));
        assert_ne!(first, progress_message(&run_id, 1));
        let len = PROGRESS_MESSAGES.len() as u64;
        assert_eq!(first, progress_message(&run_id, len));
        // A malformed id falls back to the start of the list.
        assert_eq!(progress_message("", 0), PROGRESS_MESSAGES[0]);
    }

    #[test]
    fn test_waiting_message_shows_the_progress_bar() {
        assert_eq!(
            waiting_message("", 0, 0),
            format!("{}\n`▱▱▱▱▱▱▱▱▱▱` 0 %", PROGRESS_MESSAGES[0])
        );
        assert_eq!(
            waiting_message("", 1, ESTIMATION_SEEDS * 42 / 100 + 1),
            format!("{}\n`▰▰▰▰▱▱▱▱▱▱` 42 %", PROGRESS_MESSAGES[1])
        );
        assert!(waiting_message("", 0, ESTIMATION_SEEDS).ends_with("` 99 %"));
    }
}
