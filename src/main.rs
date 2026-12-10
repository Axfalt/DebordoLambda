use aws_lambda_events::apigw::{ApiGatewayV2httpRequest, ApiGatewayV2httpResponse};
use aws_lambda_events::http::HeaderMap;
use lambda_runtime::{Error, LambdaEvent, service_fn};
use serde::Serialize;
use std::cmp;
use tracing::{error, info};

use debordo_lib::config::{
    ESTIMATION_CANCEL_BUTTON, ESTIMATION_CONFIG_BUTTON, ESTIMATION_DETAIL_BUTTON, EstimationJob,
    EstimationOptions, EstimationSource, EstimationStage, JobType, MAX_ITERATIONS,
    MAX_REPARO_TOTAL_WORK, MAX_SEARCH_TOTAL_WORK, SimConfig, SimulationCitizen, SimulationJob,
    format_conf, format_reparo_conf, parse_reparo_modal_text, parse_reparo_result_content,
    parse_result_message_content, parse_risk_percent, risk_percent_from_value,
};
use debordo_lib::discord::{
    Attachment, DiscordInteraction, DiscordResponse, interaction_types, response_types,
    verify_discord_signature,
};
use debordo_lib::estimation::ApiReport;
use debordo_lib::screenshot::{
    CAPTURE_INPUT, MAX_CAPTURE_BYTES, READ_CAPTURE_COMMAND, REVIEW_CITIZENS_BUTTON,
    review_message_conf,
};
use debordo_lib::{database, myhordes};
use estimation25_lib::parse::InputOverrides;
use estimation25_lib::sync::Mode;

async fn handler(
    event: LambdaEvent<ApiGatewayV2httpRequest>,
    sqs_client: aws_sdk_sqs::Client,
    queue_url: String,
    dynamodb_client: aws_sdk_dynamodb::Client,
    ssm_client: aws_sdk_ssm::Client,
    http_client: &reqwest::Client,
    public_key: &str,
) -> Result<ApiGatewayV2httpResponse, Error> {
    let request = event.payload;
    let body = request.body.unwrap_or_default();

    let headers = &request.headers;
    let signature = headers
        .get("x-signature-ed25519")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let timestamp = headers
        .get("x-signature-timestamp")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let skip_signature = std::env::var("SKIP_SIGNATURE_CHECK")
        .map(|v| v == "true")
        .unwrap_or(false);

    if !skip_signature && !verify_discord_signature(public_key, signature, timestamp, &body) {
        error!("Invalid Discord signature");
        return Ok(build_response(401, "Invalid signature"));
    }

    let interaction: DiscordInteraction = match serde_json::from_str(&body) {
        Ok(i) => i,
        Err(e) => {
            error!("Failed to parse interaction: {}", e);
            return Ok(build_response(400, "Invalid request body"));
        }
    };

    match interaction.interaction_type {
        interaction_types::PING => handle_ping(),
        interaction_types::APPLICATION_COMMAND => {
            let cmd_name = interaction
                .data
                .as_ref()
                .and_then(|d| d.name.as_deref())
                .unwrap_or("");

            if cmd_name == "register-key" {
                handle_register_key_command()
            } else if cmd_name == ESTIMATION_SYNC_COMMAND {
                handle_estimation_sync_command(&interaction, &dynamodb_client).await
            } else if cmd_name == "reparo" {
                handle_reparo_command(interaction, &dynamodb_client, &ssm_client, http_client).await
            } else if cmd_name == "estimation25" {
                handle_estimation25_command(
                    interaction,
                    &sqs_client,
                    &queue_url,
                    &dynamodb_client,
                    &ssm_client,
                    http_client,
                )
                .await
            } else {
                handle_command(
                    interaction,
                    &sqs_client,
                    &queue_url,
                    &dynamodb_client,
                    &ssm_client,
                    http_client,
                )
                .await
            }
        }
        interaction_types::MODAL_SUBMIT => {
            handle_modal_submit(
                interaction,
                &sqs_client,
                &queue_url,
                &dynamodb_client,
                &ssm_client,
            )
            .await
        }
        interaction_types::MESSAGE_COMPONENT => {
            handle_component_interaction(interaction, &dynamodb_client).await
        }
        _ => Ok(build_response(400, "Unknown interaction type")),
    }
}

async fn handle_component_interaction(
    interaction: DiscordInteraction,
    dynamodb_client: &aws_sdk_dynamodb::Client,
) -> Result<ApiGatewayV2httpResponse, Error> {
    let custom_id = interaction
        .data
        .as_ref()
        .and_then(|d| d.custom_id.as_deref())
        .unwrap_or_default();

    // `/estimation25` waiting message: only the caller may cancel the run.
    if let Some(run_id) = custom_id.strip_prefix(ESTIMATION_CANCEL_BUTTON) {
        let Some(user_id) = interaction.user_id() else {
            return Ok(ephemeral_message("Erreur : utilisateur inconnu."));
        };
        return match database::cancel_estimation_run(run_id, user_id, dynamodb_client).await {
            Ok(database::CancelOutcome::Cancelled) => {
                info!("Estimation run {} cancelled by its caller", run_id);
                let response = DiscordResponse {
                    response_type: response_types::UPDATE_MESSAGE,
                    data: Some(debordo_lib::discord::api::cancelled_message_body(
                        "🛑 Recherche annulée.",
                    )),
                };
                Ok(build_json_response(200, &response))
            }
            Ok(database::CancelOutcome::NotOwner) => Ok(ephemeral_message(
                "Seul l'auteur de la commande peut annuler la recherche.",
            )),
            Ok(database::CancelOutcome::Finished) => {
                Ok(ephemeral_message("La recherche est déjà terminée."))
            }
            Err(e) => {
                error!("Failed to cancel /estimation25 run {}: {}", run_id, e);
                Ok(ephemeral_message(
                    "Erreur : annulation impossible pour le moment. Réessayez.",
                ))
            }
        };
    }

    // `/estimation25`: the configuration lives in the run's DynamoDB item (kept 24 h).
    if let Some(run_id) = custom_id.strip_prefix(ESTIMATION_CONFIG_BUTTON) {
        return match database::get_estimation_config(run_id, dynamodb_client).await {
            Ok(Some(config)) => respond_with_readings_modal(&config),
            Ok(None) => Ok(ephemeral_message(
                "Configuration expirée (conservée 24 h) : relancez `/estimation25`.",
            )),
            Err(e) => {
                error!(
                    "Failed to read /estimation25 configuration {}: {}",
                    run_id, e
                );
                Ok(ephemeral_message(
                    "Erreur : configuration indisponible pour le moment. Réessayez.",
                ))
            }
        };
    }

    // `/estimation25`: the comparison of the sources lives in the run's report (kept 24 h).
    if let Some(run_id) = custom_id.strip_prefix(ESTIMATION_DETAIL_BUTTON) {
        let report = database::get_estimation_report(run_id, dynamodb_client).await;
        let report = match report {
            Ok(Some(stored)) => serde_json::from_str::<ApiReport>(&stored.json).map_err(|e| {
                error!("Unreadable /estimation25 report {}: {}", run_id, e);
            }),
            Ok(None) => {
                return Ok(ephemeral_message(
                    "Détail expiré (conservé 24 h) : relancez `/estimation25`.",
                ));
            }
            Err(e) => {
                error!("Failed to read /estimation25 report {}: {}", run_id, e);
                Err(())
            }
        };
        let Ok(report) = report else {
            return Ok(ephemeral_message(
                "Erreur : détail indisponible pour le moment. Réessayez.",
            ));
        };
        let (content, embeds) = report.detail();
        let content = debordo_lib::config::truncate_for_discord(&content, 2000, "\n…");
        let response = DiscordResponse {
            response_type: response_types::CHANNEL_MESSAGE_WITH_SOURCE,
            data: Some(serde_json::json!({
                "content": content,
                "embeds": embeds,
                "flags": 64
            })),
        };
        return Ok(build_json_response(200, &response));
    }

    if custom_id == "vconf" || custom_id.starts_with("vconf:") {
        let msg_content = interaction
            .message
            .as_ref()
            .and_then(|m| m.content.as_deref())
            .unwrap_or_default();

        let (config, citizens) = parse_result_message_content(msg_content);
        return respond_with_defenses_modal(&config, false, &citizens, false);
    }

    // Screenshot review: the configuration lives in the message's code block.
    if custom_id == REVIEW_CITIZENS_BUTTON {
        let msg_content = interaction
            .message
            .as_ref()
            .and_then(|m| m.content.as_deref())
            .unwrap_or_default();
        return match review_message_conf(msg_content) {
            Some(conf) => {
                let (mut config, citizens) = parse_complete_modal_text(conf);
                config.is_complete = true;
                respond_with_defenses_modal(&config, false, &citizens, false)
            }
            None => Ok(ephemeral_message(
                "Erreur : configuration illisible. Relancez `/debordo-complete`.",
            )),
        };
    }

    if custom_id == "vconf_reparo" {
        let msg_content = interaction
            .message
            .as_ref()
            .and_then(|m| m.content.as_deref())
            .unwrap_or_default();
        let config = parse_reparo_result_content(msg_content);
        let buildings = reparo_lib::default_buildings();

        return respond_with_buildings_modal(&config, &buildings);
    }

    let response = DiscordResponse {
        response_type: response_types::CHANNEL_MESSAGE_WITH_SOURCE,
        data: Some(serde_json::json!({
            "content": "Composant non reconnu.",
            "flags": 64
        })),
    };
    Ok(build_json_response(200, &response))
}

fn handle_ping() -> Result<ApiGatewayV2httpResponse, Error> {
    info!("Received PING, responding with PONG");
    let response = DiscordResponse {
        response_type: response_types::PONG,
        data: None,
    };
    Ok(build_json_response(200, &response))
}

/// Answer to a registered key: what the key is used for, the consent to the sync included.
const REGISTERED_KEY_MESSAGE: &str = "Votre clé API a été enregistrée de manière sécurisée.\n\
    `/estimation25` s'en sert pour lire votre ville sur MyHordes et vos relevés de la tour de guet \
    sur Gest'Hordes. Une fois la seed trouvée, il peut aussi y ajouter les relevés connus de \
    MyHordes Optimizer seul : c'est en simulation tant que vous n'activez pas \
    `/estimation25-sync mode:on`.";

const ESTIMATION_SYNC_COMMAND: &str = "estimation25-sync";

/// `/estimation25-sync mode:off|dry|on`: whether `/estimation25` copies to each source the
/// readings it lacks, stored with the user's key.
async fn handle_estimation_sync_command(
    interaction: &DiscordInteraction,
    dynamodb_client: &aws_sdk_dynamodb::Client,
) -> Result<ApiGatewayV2httpResponse, Error> {
    let Some(user_id) = interaction.user_id() else {
        return Ok(ephemeral_message("Erreur : utilisateur inconnu."));
    };
    let mode = interaction
        .data
        .as_ref()
        .and_then(|d| d.options.as_deref())
        .unwrap_or_default()
        .iter()
        .find(|o| o.name == "mode")
        .and_then(|o| o.value.as_str())
        .map(str::parse::<Mode>);
    let mode = match mode {
        Some(Ok(mode)) => mode,
        Some(Err(e)) => return Ok(ephemeral_message(&format!("Erreur : {e}."))),
        None => {
            return Ok(ephemeral_message(
                "Erreur : précisez `mode` (off, dry ou on).",
            ));
        }
    };
    match database::set_sync_mode(user_id, &mode.to_string(), dynamodb_client).await {
        Ok(true) => Ok(ephemeral_message(sync_mode_message(mode))),
        Ok(false) => Ok(ephemeral_message(
            "Enregistrez d'abord votre clé avec `/register-key` : la synchro écrit avec elle.",
        )),
        Err(e) => {
            error!("Failed to store the sync mode: {}", e);
            Ok(ephemeral_message(
                "Erreur lors de l'enregistrement du mode. Veuillez réessayer.",
            ))
        }
    }
}

fn sync_mode_message(mode: Mode) -> &'static str {
    match mode {
        Mode::Off => {
            "🔄 Synchro désactivée : `/estimation25` compare toujours MyHordes Optimizer \
                      et Gest'Hordes, sans rien proposer d'écrire."
        }
        Mode::Dry => {
            "🔄 Synchro en simulation : `/estimation25` indique les relevés qu'il \
                      ajouterait à chaque source, sans rien écrire."
        }
        Mode::On => {
            "🔄 Synchro activée : une fois la seed trouvée, `/estimation25` ajoute sur \
                     Gest'Hordes, avec votre clé, les relevés connus de MyHordes Optimizer seul. \
                     Il n'écrase jamais un relevé existant. MyHordes Optimizer reste en \
                     simulation pour l'instant."
        }
    }
}

fn handle_register_key_command() -> Result<ApiGatewayV2httpResponse, Error> {
    info!("Handling /register-key command, responding with Modal");
    let response = DiscordResponse {
        response_type: response_types::MODAL,
        data: Some(serde_json::json!({
            "title": "Enregistrer votre clé API",
            "custom_id": "register_key_modal",
            "components": [
                {
                    "type": 1,
                    "components": [
                        {
                            "type": 4,
                            "custom_id": "api_key_input",
                            "label": "Clé API MyHordes",
                            "style": 1,
                            "min_length": 1,
                            "max_length": 100,
                            "placeholder": "Entrez votre clé API...",
                            "required": true
                        }
                    ]
                }
            ]
        })),
    };
    Ok(build_json_response(200, &response))
}

async fn handle_modal_submit(
    interaction: DiscordInteraction,
    sqs_client: &aws_sdk_sqs::Client,
    queue_url: &str,
    dynamodb_client: &aws_sdk_dynamodb::Client,
    ssm_client: &aws_sdk_ssm::Client,
) -> Result<ApiGatewayV2httpResponse, Error> {
    let custom_id = interaction
        .data
        .as_ref()
        .and_then(|d| d.custom_id.clone())
        .unwrap_or_default();

    if custom_id.starts_with("dm:") {
        return handle_debordo_modal_submit(interaction, &custom_id, sqs_client, queue_url).await;
    }

    if custom_id == "rm:reparo" {
        return handle_reparo_modal_submit(interaction, sqs_client, queue_url).await;
    }

    if custom_id == ESTIMATION_MODAL_ID {
        return handle_estimation25_modal_submit(interaction, sqs_client, queue_url).await;
    }

    if custom_id != "register_key_modal" {
        error!("Received unknown modal custom_id: {}", custom_id);
        return Ok(build_response(400, "Unknown modal custom_id"));
    }

    let user_id = match interaction.user_id() {
        Some(uid) => uid,
        None => {
            error!("Could not extract user_id from modal submit");
            let response = DiscordResponse {
                response_type: response_types::CHANNEL_MESSAGE_WITH_SOURCE,
                data: Some(serde_json::json!({
                    "content": "Erreur : Impossible de récupérer votre identifiant Discord.",
                    "flags": 64
                })),
            };
            return Ok(build_json_response(200, &response));
        }
    };

    let api_key = match interaction.get_modal_value("api_key_input") {
        Some(k) => k,
        None => {
            error!("Could not extract api_key_input from modal submit");
            let response = DiscordResponse {
                response_type: response_types::CHANNEL_MESSAGE_WITH_SOURCE,
                data: Some(serde_json::json!({
                    "content": "Erreur : Le champ de la clé API est vide.",
                    "flags": 64
                })),
            };
            return Ok(build_json_response(200, &response));
        }
    };

    match database::store_user_key(user_id, api_key, dynamodb_client, ssm_client).await {
        Ok(_) => {
            let response = DiscordResponse {
                response_type: response_types::CHANNEL_MESSAGE_WITH_SOURCE,
                data: Some(serde_json::json!({
                    "content": REGISTERED_KEY_MESSAGE,
                    "flags": 64
                })),
            };
            Ok(build_json_response(200, &response))
        }
        Err(e) => {
            error!("Failed to store user key: {}", e);
            let response = DiscordResponse {
                response_type: response_types::CHANNEL_MESSAGE_WITH_SOURCE,
                data: Some(serde_json::json!({
                    "content": "Erreur lors de l'enregistrement de votre clé API. Veuillez réessayer.",
                    "flags": 64
                })),
            };
            Ok(build_json_response(200, &response))
        }
    }
}

async fn handle_command(
    interaction: DiscordInteraction,
    sqs_client: &aws_sdk_sqs::Client,
    queue_url: &str,
    dynamodb_client: &aws_sdk_dynamodb::Client,
    ssm_client: &aws_sdk_ssm::Client,
    http_client: &reqwest::Client,
) -> Result<ApiGatewayV2httpResponse, Error> {
    let token = interaction.token.clone().unwrap_or_default();
    let application_id = interaction.application_id.clone().unwrap_or_default();
    let command_name = interaction
        .data
        .as_ref()
        .and_then(|d| d.name.as_deref())
        .unwrap_or("debordo");
    let capture_url = if command_name == READ_CAPTURE_COMMAND {
        match target_message_capture_url(&interaction) {
            Ok(url) => Some(url),
            Err(message) => return Ok(ephemeral_message(message)),
        }
    } else {
        None
    };
    let is_complete_cmd = command_name == "debordo-complete"
        || command_name == "debordo_complete"
        || capture_url.is_some();

    let mut user_defense: Option<i32> = None;
    let mut user_tdg_min: Option<i32> = None;
    let mut user_tdg_max: Option<i32> = None;
    let mut user_min_def: Option<i32> = None;
    let mut user_nb_drapo: Option<i32> = None;
    let mut user_day: Option<i32> = None;
    let mut user_iterations: Option<i32> = None;
    let mut user_reactor: Option<bool> = None;
    let mut user_nb_hab: Option<i32> = None;
    let mut user_complete: Option<bool> = None;
    let mut user_interactive: Option<bool> = None;
    let mut user_defenses: Option<String> = None;
    let mut user_home_bonus: Option<i32> = None;
    let mut user_risque: Option<f64> = None;
    let mut risque_given = false;

    let options = interaction.data.as_ref().and_then(|d| d.options.as_ref());

    if let Some(opts) = options {
        for opt in opts {
            match opt.name.as_str() {
                "defense" => user_defense = opt.value.as_i64().map(|v| v as i32),
                "risque" => {
                    risque_given = true;
                    user_risque = risk_percent_from_value(&opt.value);
                }
                "tdg_min" => user_tdg_min = opt.value.as_i64().map(|v| v as i32),
                "tdg_max" => user_tdg_max = opt.value.as_i64().map(|v| v as i32),
                "min_def" => user_min_def = opt.value.as_i64().map(|v| v as i32),
                "nb_drapo" => user_nb_drapo = opt.value.as_i64().map(|v| v as i32),
                "day" => user_day = opt.value.as_i64().map(|v| v as i32),
                "iterations" => user_iterations = opt.value.as_i64().map(|v| v as i32),
                "reactor" => user_reactor = opt.value.as_bool(),
                "nb_hab" => user_nb_hab = opt.value.as_i64().map(|v| v as i32),
                "complete" => user_complete = opt.value.as_bool(),
                "interactive" => user_interactive = opt.value.as_bool(),
                "defenses" => user_defenses = opt.value.as_str().map(|s| s.to_string()),
                "home_bonus" => user_home_bonus = opt.value.as_i64().map(|v| v as i32),
                _ => {}
            }
        }
    }

    let is_complete = is_complete_cmd || user_complete.unwrap_or(false);
    let is_interactive = is_complete_cmd || user_interactive.unwrap_or(false);

    if risque_given && user_risque.is_none() {
        return Ok(ephemeral_message(
            "Erreur : `risque` doit être un pourcentage entre 0 et 100, ex. `5%`.",
        ));
    }
    if user_risque.is_some() && user_defense.is_some() {
        return Ok(ephemeral_message(
            "Erreur : indiquez soit `defense`, soit `risque`, pas les deux.",
        ));
    }
    // `/debordo-complete` takes each citizen's defense in its form, typed or from a capture.
    let has_min_def = user_min_def.is_some() || is_complete_cmd;
    let has_defense_or_risque = user_defense.is_some() || user_risque.is_some();
    let has_all_critical = has_defense_or_risque
        && user_tdg_min.is_some()
        && user_tdg_max.is_some()
        && user_min_def.is_some();

    if has_all_critical {
        info!("All critical parameters provided manually. Skipping API call.");
        let config = SimConfig {
            defense: user_defense.unwrap_or(0),
            tdg_min: user_tdg_min.unwrap(),
            tdg_max: user_tdg_max.unwrap(),
            min_def: user_min_def.unwrap(),
            nb_drapo: user_nb_drapo.unwrap_or(0),
            day: user_day.unwrap_or(1),
            iterations: user_iterations.unwrap_or(10000) as u32,
            is_reactor_built: user_reactor.unwrap_or(false),
            nb_hab: user_nb_hab.unwrap_or(40),
            is_complete,
            is_interactive,
            custom_defenses: user_defenses.clone(),
            home_bonus: user_home_bonus.unwrap_or(0),
            target_death: user_risque,
            ..Default::default()
        };

        let citizens = resolve_citizens(
            user_defenses.as_deref(),
            config.home_bonus,
            None,
            config.nb_hab,
            config.min_def,
        );

        let job = SimulationJob {
            token,
            application_id,
            config,
            citizens,
            ..Default::default()
        };

        return finalize_and_dispatch(job, sqs_client, queue_url, false).await;
    }

    let user_id = interaction.user_id().unwrap_or("");
    let user_key = if !user_id.is_empty() {
        database::get_user_key(user_id, dynamodb_client, ssm_client)
            .await
            .unwrap_or(None)
    } else {
        None
    };

    match user_key {
        None => {
            // A message command has no options: the review's form asks for the values instead.
            if capture_url.is_none()
                && (!has_defense_or_risque
                    || user_tdg_min.is_none()
                    || user_tdg_max.is_none()
                    || !has_min_def)
            {
                let error_msg = "Certains paramètres requis sont manquants (defense ou risque, tdg_min, tdg_max, min_def) et vous n'avez pas enregistré votre clé API MyHordes. Veuillez utiliser `/register-key` ou fournir tous les paramètres manuellement.";
                let response = DiscordResponse {
                    response_type: response_types::CHANNEL_MESSAGE_WITH_SOURCE,
                    data: Some(serde_json::json!({
                        "content": error_msg,
                        "flags": 64 // Ephemeral
                    })),
                };
                return Ok(build_json_response(200, &response));
            }

            let config = SimConfig {
                defense: user_defense.unwrap_or(0),
                tdg_min: user_tdg_min.unwrap_or(0),
                tdg_max: user_tdg_max.unwrap_or(0),
                min_def: user_min_def.unwrap_or(0),
                nb_drapo: user_nb_drapo.unwrap_or(0),
                day: user_day.unwrap_or(1),
                iterations: user_iterations.unwrap_or(10000) as u32,
                is_reactor_built: user_reactor.unwrap_or(false),
                nb_hab: user_nb_hab.unwrap_or(40),
                is_complete,
                is_interactive,
                custom_defenses: user_defenses.clone(),
                home_bonus: user_home_bonus.unwrap_or(0),
                target_death: user_risque,
                ..Default::default()
            };

            let citizens = resolve_citizens(
                user_defenses.as_deref(),
                config.home_bonus,
                None,
                config.nb_hab,
                config.min_def,
            );

            let job = SimulationJob {
                token,
                application_id,
                config,
                citizens,
                citizen_screenshot: capture_url,
                ..Default::default()
            };

            finalize_and_dispatch(job, sqs_client, queue_url, false).await
        }
        Some(key) => {
            match myhordes::fetch_mh_data(&key, ssm_client, http_client).await {
                Ok(mh_data) => {
                    if let Some(map) = mh_data.map {
                        let api_day = map.days;
                        let api_defense = map
                            .city
                            .as_ref()
                            .and_then(|c| c.defense.as_ref())
                            .map(|d| d.total)
                            .unwrap_or(0);
                        let api_tdg = map
                            .city
                            .as_ref()
                            .and_then(|c| c.estimations.as_ref())
                            .map(|e| (e.min, e.max));
                        let api_reactor = map
                            .city
                            .as_ref()
                            .map(|c| {
                                c.buildings.iter().any(|b| {
                                    let name = b.name.to_lowercase();
                                    name.contains("réacteur") || name.contains("reactor")
                                })
                            })
                            .unwrap_or(false);
                        let api_fortifications = map
                            .city
                            .as_ref()
                            .map(|c| {
                                c.buildings.iter().any(|b| {
                                    let name = b.name.to_lowercase();
                                    name == "habitations fortifiées"
                                        || name == "habitations fortifiees"
                                })
                            })
                            .unwrap_or(false);
                        let api_nb_hab = map.citizens.iter().filter(|c| !c.dead).count() as i32;
                        let api_min_def = map
                            .citizens
                            .iter()
                            .filter(|c| !c.dead)
                            .map(|c| c.base_def)
                            .min()
                            .unwrap_or(0);

                        let api_chaos = map.city.as_ref().and_then(|c| c.chaos).unwrap_or(false);
                        let api_devast = map.city.as_ref().and_then(|c| c.devast).unwrap_or(false);

                        // Calculer population et b_level (tercile)
                        let mut b_levels = [0; 30];
                        let mut targets = 0;
                        let mut max_b_level = -1;
                        for citizen in &map.citizens {
                            if !citizen.dead {
                                let base_def = citizen.base_def;
                                let citizen_b_level =
                                    debordo_lib::simulation::citizen_home_level(base_def);
                                max_b_level = cmp::max(max_b_level, citizen_b_level);
                                for l in 0..=citizen_b_level {
                                    if l < 30 {
                                        b_levels[l as usize] += 1;
                                    }
                                }
                                targets += 1;
                            }
                        }
                        let mut b_level = max_b_level;
                        let ceil_target_third = ((targets as f64) / 3.0).ceil() as i32;
                        let mut tercile = -1;
                        for l in (0..30).rev() {
                            if b_levels[l] >= ceil_target_third {
                                tercile = l as i32;
                                break;
                            }
                        }
                        if tercile > 0 {
                            b_level = tercile;
                        }

                        let day = user_day.unwrap_or(api_day);
                        let (api_tdg_min, api_tdg_max) =
                            api_tdg.unwrap_or_else(|| possible_attack_range(day));
                        let defense = if user_risque.is_some() {
                            0
                        } else {
                            user_defense.unwrap_or(api_defense)
                        };
                        let tdg_min = user_tdg_min.unwrap_or(api_tdg_min);
                        let tdg_max = user_tdg_max.unwrap_or(api_tdg_max);
                        let reactor = user_reactor.unwrap_or(api_reactor);
                        let nb_hab = user_nb_hab.unwrap_or(api_nb_hab);
                        let min_def = user_min_def.unwrap_or(api_min_def);
                        let nb_drapo = user_nb_drapo.unwrap_or(0);
                        let iterations = user_iterations.unwrap_or(10000) as u32;

                        // A house without upgrades has 0 defense, so min_def 0 is valid.
                        if (defense <= 0 && user_risque.is_none())
                            || tdg_min <= 0
                            || tdg_max <= 0
                            || min_def < 0
                            || nb_hab <= 0
                        {
                            let error_msg = format!(
                                "Erreur : Impossible de récupérer des données de ville valides via l'API (êtes-vous actuellement en vie dans une ville ?). Veuillez saisir les paramètres requis manuellement.\n(défense : {}, TDG : {} - {}, défense min : {}, habitants : {})",
                                defense, tdg_min, tdg_max, min_def, nb_hab
                            );
                            let response = DiscordResponse {
                                response_type: response_types::CHANNEL_MESSAGE_WITH_SOURCE,
                                data: Some(serde_json::json!({
                                    "content": error_msg,
                                    "flags": 64
                                })),
                            };
                            return Ok(build_json_response(200, &response));
                        }

                        let home_bonus =
                            user_home_bonus.unwrap_or(0) + if api_fortifications { 4 } else { 0 };

                        let citizens = resolve_citizens(
                            user_defenses.as_deref(),
                            home_bonus,
                            Some(&map.citizens),
                            nb_hab,
                            min_def,
                        );

                        let config = SimConfig {
                            defense,
                            tdg_min,
                            tdg_max,
                            min_def,
                            nb_drapo,
                            day,
                            iterations,
                            is_reactor_built: reactor,
                            nb_hab,
                            b_level: Some(b_level),
                            is_chaos: api_chaos,
                            is_devastated: api_devast,
                            is_complete,
                            is_interactive,
                            custom_defenses: user_defenses.clone(),
                            home_bonus,
                            target_death: user_risque,
                            ..Default::default()
                        };

                        let job = SimulationJob {
                            token,
                            application_id,
                            config,
                            citizens,
                            citizen_screenshot: capture_url,
                            ..Default::default()
                        };

                        finalize_and_dispatch(job, sqs_client, queue_url, true).await
                    } else {
                        let error_msg = "Erreur MyHordes : Vous ne semblez pas être actuellement incarné dans une ville active. Veuillez vous incarner ou saisir les paramètres manuellement.";
                        let response = DiscordResponse {
                            response_type: response_types::CHANNEL_MESSAGE_WITH_SOURCE,
                            data: Some(serde_json::json!({
                                "content": error_msg,
                                "flags": 64
                            })),
                        };
                        Ok(build_json_response(200, &response))
                    }
                }
                Err(e) => {
                    error!("MyHordes API call failed: {}", e);
                    if capture_url.is_none()
                        && (!has_defense_or_risque
                            || user_tdg_min.is_none()
                            || user_tdg_max.is_none()
                            || !has_min_def)
                    {
                        let error_msg = format!(
                            "Erreur de connexion à l'API MyHordes : {}. Veuillez vérifier votre clé avec `/register-key` ou saisir les paramètres requis manuellement.",
                            e
                        );
                        let response = DiscordResponse {
                            response_type: response_types::CHANNEL_MESSAGE_WITH_SOURCE,
                            data: Some(serde_json::json!({
                                "content": error_msg,
                                "flags": 64
                            })),
                        };
                        return Ok(build_json_response(200, &response));
                    }

                    let config = SimConfig {
                        defense: user_defense.unwrap_or(0),
                        tdg_min: user_tdg_min.unwrap_or(0),
                        tdg_max: user_tdg_max.unwrap_or(0),
                        min_def: user_min_def.unwrap_or(0),
                        nb_drapo: user_nb_drapo.unwrap_or(0),
                        day: user_day.unwrap_or(1),
                        iterations: user_iterations.unwrap_or(10000) as u32,
                        is_reactor_built: user_reactor.unwrap_or(false),
                        nb_hab: user_nb_hab.unwrap_or(40),
                        is_complete,
                        is_interactive,
                        custom_defenses: user_defenses.clone(),
                        home_bonus: user_home_bonus.unwrap_or(0),
                        target_death: user_risque,
                        ..Default::default()
                    };

                    let citizens = resolve_citizens(
                        user_defenses.as_deref(),
                        config.home_bonus,
                        None,
                        config.nb_hab,
                        config.min_def,
                    );

                    let job = SimulationJob {
                        token,
                        application_id,
                        config,
                        citizens,
                        citizen_screenshot: capture_url,
                        ..Default::default()
                    };

                    finalize_and_dispatch(job, sqs_client, queue_url, false).await
                }
            }
        }
    }
}

/// Whole attack range of `day`, used in place of the watchtower estimate while MyHordes has
/// none to show yet.
fn possible_attack_range(day: i32) -> (i32, i32) {
    let (min, max) = estimation25_lib::engine::attack_range(
        i64::from(day),
        estimation25_lib::AttackMode::Normal,
    );
    (min as i32, max as i32)
}

async fn handle_reparo_command(
    interaction: DiscordInteraction,
    dynamodb_client: &aws_sdk_dynamodb::Client,
    ssm_client: &aws_sdk_ssm::Client,
    http_client: &reqwest::Client,
) -> Result<ApiGatewayV2httpResponse, Error> {
    let mut user_defense: Option<i32> = None;
    let mut user_veille: Option<i32> = None;
    let mut user_tdg_min: Option<i32> = None;
    let mut user_tdg_max: Option<i32> = None;
    let mut user_iterations: Option<i32> = None;
    let mut no_api = false;

    let options = interaction.data.as_ref().and_then(|d| d.options.as_ref());
    if let Some(opts) = options {
        for opt in opts {
            match opt.name.as_str() {
                "defense" => user_defense = opt.value.as_i64().map(|v| v as i32),
                "veille" => user_veille = opt.value.as_i64().map(|v| v as i32),
                "tdg_min" => user_tdg_min = opt.value.as_i64().map(|v| v as i32),
                "tdg_max" => user_tdg_max = opt.value.as_i64().map(|v| v as i32),
                "iterations" => user_iterations = opt.value.as_i64().map(|v| v.max(0) as i32),
                "no_api" => no_api = opt.value.as_bool().unwrap_or(false),
                _ => {}
            }
        }
    }

    let iterations = (user_iterations.unwrap_or(10000) as u32).min(MAX_ITERATIONS);

    let user_id = interaction.user_id().unwrap_or("");
    let user_key = if no_api || user_id.is_empty() {
        None
    } else {
        database::get_user_key(user_id, dynamodb_client, ssm_client)
            .await
            .unwrap_or(None)
    };

    let manual_fallback = || {
        (
            user_defense,
            user_veille.unwrap_or(0),
            user_tdg_min.unwrap_or(0),
            user_tdg_max.unwrap_or(0),
            reparo_lib::default_buildings(),
        )
    };

    let (defense, veille, tdg_min, tdg_max, buildings) = match user_key {
        Some(key) => match myhordes::fetch_mh_data(&key, ssm_client, http_client).await {
            Ok(mh_data) => match mh_data.map {
                Some(map) => {
                    let is_panda = map.city.as_ref().map(|c| c.hard).unwrap_or(false);
                    if !is_panda {
                        info!(
                            "User's current town is not Pandemonium; falling back to manual /reparo parameters"
                        );
                        manual_fallback()
                    } else {
                        let is_devastated =
                            map.city.as_ref().and_then(|c| c.devast).unwrap_or(false);
                        let api_defense = if is_devastated {
                            0
                        } else {
                            map.city
                                .as_ref()
                                .and_then(|c| c.defense.as_ref())
                                .map(|d| d.total)
                                .unwrap_or(0)
                        };
                        let api_veille = map
                            .city
                            .as_ref()
                            .and_then(|c| c.defense.as_ref())
                            .map(|d| d.watchmen)
                            .unwrap_or(0);
                        let api_tdg = map
                            .city
                            .as_ref()
                            .and_then(|c| c.estimations.as_ref())
                            .map(|e| (e.min, e.max));
                        let api_buildings: Vec<reparo_lib::SimBuilding> = map
                            .city
                            .as_ref()
                            .map(|c| {
                                c.buildings
                                    .iter()
                                    .filter(|b| b.breakable && !b.temporary)
                                    .map(|b| reparo_lib::SimBuilding {
                                        name: b.name.clone(),
                                        life: b.life,
                                        max_life: b.max_life,
                                        breakable: b.breakable,
                                        temporary: b.temporary,
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();

                        let (api_tdg_min, api_tdg_max) =
                            api_tdg.unwrap_or_else(|| possible_attack_range(map.days));

                        let buildings = if api_buildings.is_empty() {
                            reparo_lib::default_buildings()
                        } else {
                            api_buildings
                        };

                        (
                            Some(user_defense.unwrap_or(api_defense)),
                            user_veille.unwrap_or(api_veille),
                            user_tdg_min.unwrap_or(api_tdg_min),
                            user_tdg_max.unwrap_or(api_tdg_max),
                            buildings,
                        )
                    }
                }
                None => manual_fallback(),
            },
            Err(e) => {
                error!("MyHordes API call failed for /reparo: {}", e);
                manual_fallback()
            }
        },
        None => manual_fallback(),
    };

    let defense = match defense {
        Some(d) if d >= 0 && veille >= 0 && tdg_min > 0 && tdg_max >= tdg_min => d,
        _ => {
            let error_msg = "Erreur : Impossible de récupérer des données de ville valides via l'API (êtes-vous actuellement en vie dans une ville ?). Veuillez utiliser `/register-key` ou fournir manuellement les paramètres `defense` (défense totale), `tdg_min` et `tdg_max` (et `veille` si des citoyens sont de garde).";
            let response = DiscordResponse {
                response_type: response_types::CHANNEL_MESSAGE_WITH_SOURCE,
                data: Some(serde_json::json!({
                    "content": error_msg,
                    "flags": 64
                })),
            };
            return Ok(build_json_response(200, &response));
        }
    };

    let config = SimConfig {
        defense,
        veille,
        tdg_min,
        tdg_max,
        iterations,
        ..Default::default()
    };

    respond_with_buildings_modal(&config, &buildings)
}

const REPARO_MODAL_MAX_LENGTH: usize = 4000;

fn respond_with_buildings_modal(
    config: &SimConfig,
    buildings: &[reparo_lib::SimBuilding],
) -> Result<ApiGatewayV2httpResponse, Error> {
    info!("Responding with reparo buildings edit modal");

    let buildings_str = debordo_lib::config::truncate_for_discord(
        &format_reparo_conf(config, buildings),
        REPARO_MODAL_MAX_LENGTH,
        "\n… (liste tronquée, trop de bâtiments pour le modal)",
    );

    let response = DiscordResponse {
        response_type: response_types::MODAL,
        data: Some(serde_json::json!({
            "title": "Configuration & Bâtiments",
            "custom_id": "rm:reparo",
            "components": [
                {
                    "type": 1, // ACTION_ROW
                    "components": [
                        {
                            "type": 4, // TEXT_INPUT
                            "custom_id": "buildings_input",
                            "label": "Configuration et bâtiments",
                            "style": 2, // PARAGRAPH
                            "min_length": 1,
                            "max_length": REPARO_MODAL_MAX_LENGTH,
                            "value": buildings_str,
                            "required": true
                        }
                    ]
                }
            ]
        })),
    };

    Ok(build_json_response(200, &response))
}

async fn handle_reparo_modal_submit(
    interaction: DiscordInteraction,
    sqs_client: &aws_sdk_sqs::Client,
    queue_url: &str,
) -> Result<ApiGatewayV2httpResponse, Error> {
    info!("Handling reparo configuration modal submission");

    let token = interaction.token.clone().unwrap_or_default();
    let application_id = interaction.application_id.clone().unwrap_or_default();

    let buildings_val = interaction.get_modal_value("buildings_input").unwrap_or("");
    let (config, buildings) = parse_reparo_modal_text(buildings_val);

    if config.defense < 0
        || config.veille < 0
        || config.tdg_min <= 0
        || config.tdg_max < config.tdg_min
        || config.iterations == 0
        || buildings.is_empty()
    {
        let error_msg = "Erreur : configuration invalide. Vérifiez `defense`, `veille`, `tdg` (min-max), `iterations` (doit être > 0) et la liste des bâtiments (format `Nom: vie/vie_max`).";
        let response = DiscordResponse {
            response_type: response_types::CHANNEL_MESSAGE_WITH_SOURCE,
            data: Some(serde_json::json!({
                "content": error_msg,
                "flags": 64
            })),
        };
        return Ok(build_json_response(200, &response));
    }

    let tdg_range_width = (config.tdg_max - config.tdg_min + 1) as u64;
    let total_work = config.iterations as u64 * tdg_range_width;
    if total_work > MAX_REPARO_TOTAL_WORK {
        let error_msg = format!(
            "Erreur : itérations ({}) × plage TDG ({}-{}, largeur {}) dépasse la limite autorisée. Réduisez le nombre d'itérations ou resserrez la plage TDG.",
            config.iterations, config.tdg_min, config.tdg_max, tdg_range_width
        );
        let response = DiscordResponse {
            response_type: response_types::CHANNEL_MESSAGE_WITH_SOURCE,
            data: Some(serde_json::json!({
                "content": error_msg,
                "flags": 64
            })),
        };
        return Ok(build_json_response(200, &response));
    }

    let job = SimulationJob {
        token,
        application_id,
        config,
        citizens: Vec::new(),
        job_type: JobType::Reparation,
        buildings,
        ..Default::default()
    };

    enqueue_simulation(&job, sqs_client, queue_url).await
}

const ESTIMATION_MODAL_ID: &str = "em:estimation25";
const ESTIMATION_MODAL_INPUT: &str = "readings_input";
/// Limite `max_length` du champ TEXT_INPUT du modal Discord de /estimation25.
const ESTIMATION_MODAL_MAX_LENGTH: usize = 4000;

/// `/estimation25`: readings from MyHordes Optimizer (explicit `town_id` + `day`, or the town of
/// the key registered with `/register-key`), or pasted in a modal otherwise.
async fn handle_estimation25_command(
    interaction: DiscordInteraction,
    sqs_client: &aws_sdk_sqs::Client,
    queue_url: &str,
    dynamodb_client: &aws_sdk_dynamodb::Client,
    ssm_client: &aws_sdk_ssm::Client,
    http_client: &reqwest::Client,
) -> Result<ApiGatewayV2httpResponse, Error> {
    let options = interaction
        .data
        .as_ref()
        .and_then(|d| d.options.as_deref())
        .unwrap_or_default();
    let opts = EstimationOptions::from_options(options);
    if opts.paste {
        return respond_with_readings_modal(&estimation_modal_prefill(&opts.overrides));
    }

    // The registered key fills in whatever town or day the options leave out.
    let needs_town = opts.town_id.is_none() || opts.overrides.day.is_none();
    let user_id = interaction.user_id().unwrap_or("");
    let user_key = if opts.no_api || !needs_town || user_id.is_empty() {
        None
    } else {
        database::get_user_key(user_id, dynamodb_client, ssm_client)
            .await
            .unwrap_or(None)
    };
    let map = match user_key {
        Some(key) => match myhordes::fetch_mh_data(&key, ssm_client, http_client).await {
            Ok(data) => data.map,
            Err(e) => {
                error!("MyHordes API call failed for /estimation25: {}", e);
                None
            }
        },
        None => None,
    };

    let town_id = opts.town_id.or(map.as_ref().and_then(|m| m.id));
    let day = opts
        .overrides
        .day
        .or(map.as_ref().map(|m| i64::from(m.days)));
    // The Pandemonium flag describes the user's own town only.
    let pandemonium = map
        .as_ref()
        .filter(|m| m.id.is_some() && m.id == town_id)
        .and_then(|m| m.city.as_ref())
        .is_some_and(|c| c.hard);

    // Gest'Hordes gives the readings of the key owner's own town only.
    let gesthordes = map
        .as_ref()
        .is_some_and(|m| m.id.is_some() && m.id == town_id);

    let (town_id, day) = match (town_id, day) {
        (Some(town_id), Some(day)) => (town_id, day),
        (Some(_), None) => {
            return Ok(ephemeral_message(
                "Erreur : précisez `day` (jour actuel de la ville) avec `town_id`, ou enregistrez votre clé via `/register-key`.",
            ));
        }
        // Neither a town nor a usable key: paste the readings instead.
        (None, _) => {
            return respond_with_readings_modal(&estimation_modal_prefill(&opts.overrides));
        }
    };

    let job = estimation_plan_job(
        &interaction,
        EstimationSource::Api {
            town_id,
            day,
            pandemonium,
            gesthordes,
        },
        opts.overrides,
    );
    enqueue_simulation(&job, sqs_client, queue_url).await
}

fn estimation_plan_job(
    interaction: &DiscordInteraction,
    source: EstimationSource,
    overrides: InputOverrides,
) -> SimulationJob {
    SimulationJob {
        token: interaction.token.clone().unwrap_or_default(),
        application_id: interaction.application_id.clone().unwrap_or_default(),
        job_type: JobType::Estimation,
        estimation: Some(EstimationJob {
            overrides,
            stage: EstimationStage::Plan { source },
            user_id: interaction.user_id().map(str::to_string),
        }),
        ..Default::default()
    }
}

/// Key lines understood by the readings parser, so the command options survive the modal.
fn estimation_modal_prefill(o: &InputOverrides) -> String {
    let mut text = String::new();
    if let Some(day) = o.day {
        text.push_str(&format!("jour: {day}\n"));
    }
    if o.future == Some(true) {
        text.push_str("demain: oui\n");
    }
    text.push_str(&estimation25_lib::parse::format_overrides(o));
    text.truncate(text.trim_end().len());
    text
}

/// The readings modal, pre-filled with `prefill` (option lines, or a whole configuration from the
/// "Voir la configuration" button).
fn respond_with_readings_modal(prefill: &str) -> Result<ApiGatewayV2httpResponse, Error> {
    info!("Responding with /estimation25 readings modal");
    let prefill = debordo_lib::config::truncate_for_discord(
        prefill,
        ESTIMATION_MODAL_MAX_LENGTH,
        "\n… (tronqué)",
    );
    let mut input = serde_json::json!({
        "type": 4, // TEXT_INPUT
        "custom_id": ESTIMATION_MODAL_INPUT,
        "label": "Relevés de la tour de guet",
        "style": 2, // PARAGRAPH
        "min_length": 1,
        "max_length": ESTIMATION_MODAL_MAX_LENGTH,
        "placeholder": "town_id: 8084 (sans relevés : lus sur MHO)\njour: 25\nEstimation J25\n33% : 9236 - 10804",
        "required": true
    });
    if !prefill.is_empty() {
        input["value"] = serde_json::Value::String(prefill);
    }

    let response = DiscordResponse {
        response_type: response_types::MODAL,
        data: Some(serde_json::json!({
            "title": "Estimation de l'attaque",
            "custom_id": ESTIMATION_MODAL_ID,
            "components": [
                {
                    "type": 1, // ACTION_ROW
                    "components": [input]
                }
            ]
        })),
    };
    Ok(build_json_response(200, &response))
}

/// Error for pasted `key: value` lines the readings parser did not understand: a mistyped
/// setting would otherwise be dropped silently and change the search.
fn unknown_settings_message(lines: &[String]) -> String {
    let listed: Vec<String> = lines.iter().map(|l| format!("`{l}`")).collect();
    format!(
        "Erreur : réglage non compris : {}.\nRéglages acceptés : `town_id`, `jour`, `âmes`, \
         `âmes veille`, `pénalité`, `pénalité veille`, `âmes max`, `demain` \
         (ex. `pénalité veille: 0.04`).",
        listed.join(", ")
    )
}

async fn handle_estimation25_modal_submit(
    interaction: DiscordInteraction,
    sqs_client: &aws_sdk_sqs::Client,
    queue_url: &str,
) -> Result<ApiGatewayV2httpResponse, Error> {
    info!("Handling /estimation25 readings modal submission");
    let text = interaction
        .get_modal_value(ESTIMATION_MODAL_INPUT)
        .unwrap_or("")
        .to_string();

    // Same checks as the worker's plan stage, answered right away and privately.
    let parsed = estimation25_lib::parse_text(&text);
    if !parsed.unknown_settings.is_empty() {
        return Ok(ephemeral_message(&unknown_settings_message(
            &parsed.unknown_settings,
        )));
    }

    // No reading but a town ("Voir la configuration" with the readings removed): fetch them
    // again from MyHordes Optimizer, with the pasted settings.
    if parsed.readings.is_empty() && parsed.planner.is_empty() {
        if let Some(town_id) = parsed.town_id {
            let Some(day) = parsed.day else {
                return Ok(ephemeral_message(
                    "Erreur : jour manquant : précisez `jour: N` avec `town_id`.",
                ));
            };
            let overrides = InputOverrides {
                future: parsed.future,
                ..parsed.settings(&InputOverrides::default())
            };
            let job = estimation_plan_job(
                &interaction,
                EstimationSource::Api {
                    town_id,
                    day,
                    pandemonium: false,
                    gesthordes: false,
                },
                overrides,
            );
            return enqueue_simulation(&job, sqs_client, queue_url).await;
        }
    }
    let checked = parsed
        .into_input(&InputOverrides::default())
        .and_then(|input| {
            estimation25_lib::check_input(&input, &estimation25_lib::EstimConf::default())
        });
    if let Err(e) = checked {
        return Ok(ephemeral_message(&format!("Erreur : {e}")));
    }

    let job = estimation_plan_job(
        &interaction,
        EstimationSource::Text(text),
        InputOverrides::default(),
    );
    enqueue_simulation(&job, sqs_client, queue_url).await
}

async fn finalize_and_dispatch(
    mut job: SimulationJob,
    sqs_client: &aws_sdk_sqs::Client,
    queue_url: &str,
    is_api: bool,
) -> Result<ApiGatewayV2httpResponse, Error> {
    // The form comes after the capture is read, from the review message.
    if job.citizen_screenshot.is_some() {
        job.citizens_from_api = is_api && !job.citizens.is_empty();
        return enqueue_simulation(&job, sqs_client, queue_url).await;
    }

    if job.config.is_interactive || (job.config.is_complete && job.config.custom_defenses.is_none())
    {
        return respond_with_defenses_modal(
            &job.config,
            is_api,
            &job.citizens,
            job.config.is_complete,
        );
    }

    enqueue_simulation(&job, sqs_client, queue_url).await
}

async fn enqueue_simulation(
    job: &SimulationJob,
    sqs_client: &aws_sdk_sqs::Client,
    queue_url: &str,
) -> Result<ApiGatewayV2httpResponse, Error> {
    if let Some(error_msg) = defense_search_work_error(job) {
        return Ok(ephemeral_message(&error_msg));
    }

    let job_json = serde_json::to_string(job)?;

    sqs_client
        .send_message()
        .queue_url(queue_url)
        .message_body(job_json)
        .send()
        .await?;

    info!("Simulation job enqueued to SQS");

    let response = DiscordResponse {
        response_type: response_types::DEFERRED_CHANNEL_MESSAGE_WITH_SOURCE,
        data: None,
    };
    Ok(build_json_response(200, &response))
}

fn defense_search_work_error(job: &SimulationJob) -> Option<String> {
    let config = &job.config;
    if job.job_type != JobType::Debordo || config.target_death.is_none() {
        return None;
    }
    let tdg_width = (config.tdg_max - config.tdg_min + 1).max(0) as u64;
    if config.iterations as u64 * tdg_width <= MAX_SEARCH_TOTAL_WORK {
        return None;
    }
    Some(format!(
        "Erreur : avec `risque`, itérations ({}) × largeur de la TDG ({}) ne doit pas dépasser {}. Réduisez le nombre d'itérations ou resserrez la plage TDG.",
        config.iterations, tdg_width, MAX_SEARCH_TOTAL_WORK
    ))
}

/// The URL of a file uploaded in the form, or why it can't be used.
fn validated_capture_url(
    interaction: &DiscordInteraction,
    attachment_id: &str,
) -> Result<String, &'static str> {
    let attachment = interaction
        .attachment(attachment_id)
        .ok_or("Erreur : capture introuvable. Réessayez.")?;
    checked_capture_url(attachment)
}

/// The URL of the capture in the message command's target message, or why it can't be used.
fn target_message_capture_url(interaction: &DiscordInteraction) -> Result<String, &'static str> {
    match interaction.target_message_attachments() {
        [attachment] => checked_capture_url(attachment),
        [] => Err(
            "Erreur : ce message n'a pas de capture. Collez-la dans le salon, envoyez-la, puis utilisez la commande sur ce message.",
        ),
        _ => Err("Erreur : ce message contient plusieurs fichiers. Envoyez une seule capture."),
    }
}

fn checked_capture_url(attachment: &Attachment) -> Result<String, &'static str> {
    info!(
        "Capture attachment: type {:?}, {} bytes",
        attachment.content_type, attachment.size
    );
    // Discord's type is only a hint and can be missing: the worker checks the file itself.
    if attachment
        .content_type
        .as_deref()
        .is_some_and(|content_type| !content_type.starts_with("image/"))
    {
        return Err("Erreur : la capture doit être une image PNG, JPEG ou WebP.");
    }
    if attachment.size > MAX_CAPTURE_BYTES {
        return Err("Erreur : la capture ne doit pas dépasser 5 Mo.");
    }
    Ok(attachment.url.clone())
}

fn ephemeral_message(content: &str) -> ApiGatewayV2httpResponse {
    let response = DiscordResponse {
        response_type: response_types::CHANNEL_MESSAGE_WITH_SOURCE,
        data: Some(serde_json::json!({
            "content": content,
            "flags": 64
        })),
    };
    build_json_response(200, &response)
}

fn parse_custom_defenses(defenses_str: &str) -> std::collections::HashMap<String, i32> {
    let mut map = std::collections::HashMap::new();
    for part in defenses_str.split([',', '\n', '\r']) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(pos) = part.rfind(':') {
            let name = part[..pos].trim().to_lowercase();
            let def_str = part[pos + 1..].trim();
            if let Ok(def) = def_str.parse::<i32>() {
                map.insert(name, def);
            }
        }
    }
    map
}

fn resolve_citizens(
    custom_defenses_str: Option<&str>,
    home_bonus: i32,
    api_citizens: Option<&[myhordes::MHCitizen]>,
    nb_hab: i32,
    min_def: i32,
) -> Vec<SimulationCitizen> {
    let mut citizens = Vec::new();
    let custom_map = custom_defenses_str
        .map(parse_custom_defenses)
        .unwrap_or_default();

    if let Some(api_list) = api_citizens {
        // Mode API: Iterate through alive API citizens
        for citizen in api_list {
            if !citizen.dead {
                let name_lower = citizen.name.to_lowercase();
                let defense = if let Some(&custom_def) = custom_map.get(&name_lower) {
                    custom_def
                } else {
                    let job_uid = citizen
                        .job
                        .as_ref()
                        .map(|j| j.uid.to_lowercase())
                        .unwrap_or_default();

                    let is_guardian = job_uid == "shield";
                    let is_resident = job_uid == "basic";

                    let job_bonus = if is_guardian {
                        3 // Guardian (+3)
                    } else if is_resident {
                        0 // Resident (+0)
                    } else {
                        2 // Other Hero professions (+2)
                    };
                    citizen.base_def + home_bonus + job_bonus
                };
                citizens.push(SimulationCitizen {
                    name: citizen.name.clone(),
                    defense,
                });
            }
        }
    } else {
        let mut added_names = std::collections::HashSet::new();

        if let Some(s) = custom_defenses_str {
            for part in s.split([',', '\n', '\r']) {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                if let Some(pos) = part.rfind(':') {
                    let name = part[..pos].trim();
                    let name_lower = name.to_lowercase();
                    if added_names.contains(&name_lower) {
                        continue;
                    }
                    let def_str = part[pos + 1..].trim();
                    if let Ok(def) = def_str.parse::<i32>() {
                        citizens.push(SimulationCitizen {
                            name: name.to_string(),
                            defense: def,
                        });
                        added_names.insert(name_lower);
                    }
                }
            }
        }

        let mut count = 1;
        while citizens.len() < nb_hab as usize {
            let gen_name = format!("Citoyen {}", count);
            let gen_name_lower = gen_name.to_lowercase();
            if !added_names.contains(&gen_name_lower) {
                citizens.push(SimulationCitizen {
                    name: gen_name,
                    defense: min_def + home_bonus,
                });
            }
            count += 1;
        }

        citizens.truncate(nb_hab as usize);
    }

    citizens
}

// ============================================================================
// RESPONSE BUILDERS
// ============================================================================

fn build_response(status_code: i64, body: &str) -> ApiGatewayV2httpResponse {
    let mut r = ApiGatewayV2httpResponse::default();
    r.status_code = status_code;
    r.body = Some(aws_lambda_events::encodings::Body::Text(body.to_string()));
    r
}

fn build_json_response<T: Serialize>(status_code: i64, body: &T) -> ApiGatewayV2httpResponse {
    let json_body = serde_json::to_string(body).unwrap_or_default();
    let mut headers = HeaderMap::new();
    headers.insert("Content-Type", "application/json".parse().unwrap());

    let mut r = ApiGatewayV2httpResponse::default();
    r.status_code = status_code;
    r.headers = headers;
    r.body = Some(aws_lambda_events::encodings::Body::Text(json_body));
    r
}

fn parse_complete_modal_text(text: &str) -> (SimConfig, Vec<SimulationCitizen>) {
    let mut config = SimConfig {
        iterations: 10000,
        day: 1,
        nb_hab: 40,
        ..Default::default()
    };
    let mut citizens = Vec::new();

    for line in text.split(['\n', '\r']) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('-') {
            continue;
        }

        if let Some(pos) = line.find(':') {
            let key = line[..pos].trim().to_lowercase();
            let val_str = line[pos + 1..].trim();

            match key.as_str() {
                "defense" | "défense" => {
                    if let Ok(v) = val_str.parse::<i32>() {
                        config.defense = v;
                    }
                }
                "risque" | "risque_cible" => config.target_death = parse_risk_percent(val_str),
                "tdg" | "estimations" => {
                    if let Some(dash_pos) = val_str.find('-') {
                        if let Ok(mn) = val_str[..dash_pos].trim().parse::<i32>() {
                            config.tdg_min = mn;
                        }
                        if let Ok(mx) = val_str[dash_pos + 1..].trim().parse::<i32>() {
                            config.tdg_max = mx;
                        }
                    } else if let Ok(v) = val_str.parse::<i32>() {
                        config.tdg_min = v;
                        config.tdg_max = v;
                    }
                }
                "tdg_min" => {
                    if let Ok(v) = val_str.parse::<i32>() {
                        config.tdg_min = v;
                    }
                }
                "tdg_max" => {
                    if let Ok(v) = val_str.parse::<i32>() {
                        config.tdg_max = v;
                    }
                }
                "min_def" | "defense_minimale" | "défense_minimale" => {
                    if let Ok(v) = val_str.parse::<i32>() {
                        config.min_def = v;
                    }
                }
                "day" | "jour" => {
                    if let Ok(v) = val_str.parse::<i32>() {
                        config.day = v;
                    }
                }
                "iterations" | "itérations" => {
                    if let Ok(v) = val_str.parse::<u32>() {
                        config.iterations = v;
                    }
                }
                "reactor" | "réacteur" => {
                    let lower = val_str.to_lowercase();
                    config.is_reactor_built = lower == "true"
                        || lower == "1"
                        || lower == "oui"
                        || lower == "yes"
                        || lower == "y";
                }
                "nb_hab" => {
                    if val_str.to_lowercase() != "none"
                        && val_str.to_lowercase() != "n"
                        && let Ok(v) = val_str.parse::<i32>()
                    {
                        config.nb_hab = v;
                    }
                }
                "b_level" => {
                    if val_str.to_lowercase() != "none"
                        && val_str.to_lowercase() != "n"
                        && let Ok(v) = val_str.parse::<i32>()
                    {
                        config.b_level = Some(v);
                    }
                }
                "chaos" => {
                    let lower = val_str.to_lowercase();
                    config.is_chaos = lower == "true"
                        || lower == "1"
                        || lower == "oui"
                        || lower == "yes"
                        || lower == "y";
                }
                "devastated" | "dévastée" | "devast" => {
                    let lower = val_str.to_lowercase();
                    config.is_devastated = lower == "true"
                        || lower == "1"
                        || lower == "oui"
                        || lower == "yes"
                        || lower == "y";
                }
                "nb_drapo" => {
                    if let Ok(v) = val_str.parse::<i32>() {
                        config.nb_drapo = v;
                    }
                }
                "home_bonus" | "bonus_maison" => {
                    if let Ok(v) = val_str.parse::<i32>() {
                        config.home_bonus = v;
                    }
                }
                _ => {
                    if let Ok(def) = val_str.parse::<i32>() {
                        let name = line[..pos].trim().to_string();
                        citizens.push(SimulationCitizen { name, defense: def });
                    }
                }
            }
        }
    }

    (config, citizens)
}

/// The components of the defenses form with its file upload, which must sit in labels.
fn defenses_modal_with_upload(citizens_str: &str) -> serde_json::Value {
    serde_json::json!([
        {
            "type": 18, // LABEL
            "label": "Configuration et défenses",
            "component": {
                "type": 4, // TEXT_INPUT
                "custom_id": "defenses_input",
                "style": 2, // PARAGRAPH
                "min_length": 1,
                "max_length": 4000,
                "value": citizens_str,
                "required": true
            }
        },
        {
            "type": 18, // LABEL
            "label": "Capture de la liste des citoyens",
            "description": "Facultatif : remplace les défenses ci-dessus (PNG, JPEG ou WebP, 5 Mo max).",
            "component": {
                "type": 19, // FILE_UPLOAD
                "custom_id": CAPTURE_INPUT,
                "min_values": 0,
                "max_values": 1,
                "required": false,
                "file_types": [".png", ".jpg", ".jpeg", ".webp"]
            }
        }
    ])
}

fn respond_with_defenses_modal(
    config: &SimConfig,
    is_api: bool,
    citizens: &[SimulationCitizen],
    with_capture_upload: bool,
) -> Result<ApiGatewayV2httpResponse, Error> {
    info!("Responding with defenses edit modal");

    let mode_tag = if config.is_complete { "comp" } else { "std" };
    let custom_id = if is_api {
        format!("dm:api:{}", mode_tag)
    } else {
        format!("dm:manual:{}", mode_tag)
    };

    let citizens_str = format_conf(config, citizens);

    let response = DiscordResponse {
        response_type: response_types::MODAL,
        data: Some(serde_json::json!({
            "title": "Configuration & Défenses",
            "custom_id": custom_id,
            "components": if with_capture_upload {
                defenses_modal_with_upload(&citizens_str)
            } else {
                serde_json::json!([
                    {
                        "type": 1, // ACTION_ROW
                        "components": [
                            {
                                "type": 4, // TEXT_INPUT
                                "custom_id": "defenses_input",
                                "label": "Configuration et défenses",
                                "style": 2, // PARAGRAPH
                                "min_length": 1,
                                "max_length": 4000,
                                "value": citizens_str,
                                "required": true
                            }
                        ]
                    }
                ])
            }
        })),
    };

    Ok(build_json_response(200, &response))
}

async fn handle_debordo_modal_submit(
    interaction: DiscordInteraction,
    custom_id: &str,
    sqs_client: &aws_sdk_sqs::Client,
    queue_url: &str,
) -> Result<ApiGatewayV2httpResponse, Error> {
    info!("Handling debordo configuration modal submission");

    let was_complete = custom_id.contains("comp");

    let token = interaction.token.clone().unwrap_or_default();
    let application_id = interaction.application_id.clone().unwrap_or_default();

    let defenses_val = interaction.get_modal_value("defenses_input").unwrap_or("");

    let (mut config, citizens) = parse_complete_modal_text(defenses_val);
    config.is_complete = was_complete;
    config.custom_defenses = Some(defenses_val.to_string());

    let capture_url = match interaction.get_modal_files(CAPTURE_INPUT).first() {
        Some(id) => match validated_capture_url(&interaction, id) {
            Ok(url) => Some(url),
            Err(message) => return Ok(ephemeral_message(message)),
        },
        None => None,
    };
    // In the API's form, the citizens listed are the town's real ones.
    let citizens_from_api = custom_id.contains(":api:") && !citizens.is_empty();

    let job = SimulationJob {
        token,
        application_id,
        config,
        citizens,
        citizen_screenshot: capture_url,
        citizens_from_api,
        ..Default::default()
    };

    enqueue_simulation(&job, sqs_client, queue_url).await
}

// ============================================================================
// ENTRYPOINT
// ============================================================================

#[tokio::main]
async fn main() -> Result<(), Error> {
    // Initialiser le logging structuré pour CloudWatch (INFO, sauf si RUST_LOG dit autre chose)
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::builder()
                .with_default_directive(tracing::level_filters::LevelFilter::INFO.into())
                .from_env_lossy(),
        )
        .init();

    let aws_config = aws_config::load_from_env().await;
    let sqs_client = aws_sdk_sqs::Client::new(&aws_config);
    let dynamodb_client = aws_sdk_dynamodb::Client::new(&aws_config);
    let ssm_client = aws_sdk_ssm::Client::new(&aws_config);
    let http_client = reqwest::Client::new();
    let queue_url = std::env::var("SQS_QUEUE_URL").expect("SQS_QUEUE_URL must be set");
    let public_key = std::env::var("DISCORD_PUBLIC_KEY").expect("DISCORD_PUBLIC_KEY must be set");

    info!("Starting DebordoLambda Discord handler");

    lambda_runtime::run(service_fn(move |event| {
        let client = sqs_client.clone();
        let url = queue_url.clone();
        let db = dynamodb_client.clone();
        let ssm = ssm_client.clone();
        let http = http_client.clone();
        let pkey = public_key.clone();
        async move { handler(event, client, url, db, ssm, &http, &pkey).await }
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_possible_attack_range_matches_myhordes_formula() {
        // round(1.1 * (13 * 0.75 + 2.5)^3) and round(1.1 * (14 * 0.75 + 3.5)^3)
        assert_eq!(possible_attack_range(14), (2022, 3018));
        // Day 1: round(0.75 * 3.25^3) and round(0.5 * 4.25^3)
        assert_eq!(possible_attack_range(1), (26, 38));
    }

    #[test]
    fn test_resolve_citizens_applies_home_bonus() {
        let citizens = resolve_citizens(Some("Axfalt:10"), 4, None, 2, 5);
        assert_eq!(citizens.len(), 2);
        assert_eq!(citizens[0].name, "Axfalt");
        assert_eq!(citizens[0].defense, 10); // Custom defense used as-is
        assert_eq!(citizens[1].name, "Citoyen 1");
        assert_eq!(citizens[1].defense, 9); // 5 (min_def) + 4 (home_bonus)
    }

    fn capture_interaction(content_type: &str, size: u64) -> DiscordInteraction {
        serde_json::from_value(serde_json::json!({
            "type": 2,
            "data": {
                "resolved": {
                    "attachments": {
                        "1": {
                            "url": "https://cdn.discordapp.com/a.png",
                            "content_type": content_type,
                            "size": size
                        }
                    }
                }
            }
        }))
        .unwrap()
    }

    fn message_command_interaction(attachments: serde_json::Value) -> DiscordInteraction {
        serde_json::from_value(serde_json::json!({
            "type": 2,
            "data": {
                "name": READ_CAPTURE_COMMAND,
                "type": 3,
                "target_id": "42",
                "resolved": {"messages": {"42": {"attachments": attachments}}}
            }
        }))
        .unwrap()
    }

    #[test]
    fn test_message_command_takes_a_single_valid_capture() {
        let png = serde_json::json!({
            "url": "https://cdn.discordapp.com/a.png",
            "content_type": "image/png",
            "size": 1000
        });
        let text = serde_json::json!({
            "url": "https://cdn.discordapp.com/a.txt",
            "content_type": "text/plain",
            "size": 1000
        });
        let untyped = serde_json::json!({
            "url": "https://cdn.discordapp.com/b.png",
            "size": 1000
        });

        let one = message_command_interaction(serde_json::json!([png]));
        assert_eq!(
            target_message_capture_url(&one).as_deref(),
            Ok("https://cdn.discordapp.com/a.png")
        );
        let none = message_command_interaction(serde_json::json!([]));
        assert!(target_message_capture_url(&none).is_err());
        let two = message_command_interaction(serde_json::json!([png, png]));
        assert!(target_message_capture_url(&two).is_err());
        let wrong_type = message_command_interaction(serde_json::json!([text]));
        assert!(target_message_capture_url(&wrong_type).is_err());
        // The worker checks the file itself when Discord gives no type.
        let no_type = message_command_interaction(serde_json::json!([untyped]));
        assert_eq!(
            target_message_capture_url(&no_type).as_deref(),
            Ok("https://cdn.discordapp.com/b.png")
        );
    }

    #[test]
    fn test_capture_validation() {
        let png = capture_interaction("image/png", 1000);
        assert_eq!(
            validated_capture_url(&png, "1").as_deref(),
            Ok("https://cdn.discordapp.com/a.png")
        );
        assert!(validated_capture_url(&png, "2").is_err());
        let webp = capture_interaction("image/webp", 1000);
        assert!(validated_capture_url(&webp, "1").is_ok());
        let text = capture_interaction("text/plain", 1000);
        assert!(validated_capture_url(&text, "1").is_err());
        let large = capture_interaction("image/jpeg", MAX_CAPTURE_BYTES + 1);
        assert!(validated_capture_url(&large, "1").is_err());
    }

    #[test]
    fn test_upload_form_respects_discord_limits() {
        let components = defenses_modal_with_upload("defense: 100");
        let labels = components.as_array().unwrap();
        for label in labels {
            assert_eq!(label["type"], 18);
            assert!(label["label"].as_str().unwrap().chars().count() <= 45);
            let description = label["description"].as_str().unwrap_or_default();
            assert!(description.chars().count() <= 100);
        }
        assert_eq!(labels[0]["component"]["custom_id"], "defenses_input");
        assert_eq!(labels[0]["component"]["value"], "defense: 100");
        assert!(
            labels[0]["component"].get("label").is_none(),
            "deprecated inside a label"
        );
        assert_eq!(labels[1]["component"]["type"], 19);
        assert_eq!(labels[1]["component"]["required"], false);
        assert_eq!(labels[1]["component"]["min_values"], 0);
    }

    #[test]
    fn test_review_message_configuration_survives_the_modal_parser() {
        let config = SimConfig {
            defense: 250,
            tdg_min: 300,
            tdg_max: 320,
            day: 7,
            iterations: 10000,
            nb_hab: 2,
            is_reactor_built: true,
            is_complete: true,
            ..Default::default()
        };
        let citizens = [
            SimulationCitizen {
                name: "Csag".to_string(),
                defense: 0,
            },
            SimulationCitizen {
                name: "Axfalt".to_string(),
                defense: 12,
            },
        ];
        let message = debordo_lib::screenshot::review_message(
            2,
            &format_conf(&config, &citizens),
            &["Attention : relisez.".to_string()],
        )
        .unwrap();

        let (parsed, parsed_citizens) =
            parse_complete_modal_text(review_message_conf(&message).unwrap());
        assert_eq!(parsed.defense, 250);
        assert_eq!((parsed.tdg_min, parsed.tdg_max), (300, 320));
        assert_eq!(parsed.day, 7);
        assert!(parsed.is_reactor_built);
        assert_eq!(parsed_citizens.len(), 2);
        assert_eq!(parsed_citizens[0].name, "Axfalt");
        assert_eq!(parsed_citizens[0].defense, 12);
        assert_eq!(parsed_citizens[1].name, "Csag");
        assert_eq!(parsed_citizens[1].defense, 0);
    }

    #[test]
    fn test_parse_complete_modal_text_reads_risque() {
        let (config, citizens) =
            parse_complete_modal_text("risque: 2,5 %\ntdg: 100-120\nmin_def: 10");
        assert_eq!(config.target_death, Some(2.5));
        assert_eq!(config.tdg_min, 100);
        assert!(
            citizens.is_empty(),
            "`risque` must not be read as a citizen"
        );
    }

    #[test]
    fn test_defense_search_work_limit() {
        let job = |iterations: u32, target_death: Option<f64>| SimulationJob {
            config: SimConfig {
                tdg_min: 1,
                tdg_max: 100,
                iterations,
                target_death,
                ..Default::default()
            },
            ..Default::default()
        };
        let limit = (MAX_SEARCH_TOTAL_WORK / 100) as u32;
        assert!(defense_search_work_error(&job(limit, Some(5.0))).is_none());
        assert!(defense_search_work_error(&job(limit + 1, Some(5.0))).is_some());
        assert!(
            defense_search_work_error(&job(limit + 1, None)).is_none(),
            "the limit only applies to defense searches"
        );
    }
}
