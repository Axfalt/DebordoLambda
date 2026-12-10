//! `/estimation25` with MyHordes Optimizer and Gest'Hordes: the report the plan stage keeps for
//! a run, what it adds to the result, the "Voir le détail" tables, and the HTTP calls of the
//! readings and of the sync.

use estimation25_lib::Reading;
use estimation25_lib::gh::{self, GhError, GhTdg};
use estimation25_lib::mho::{self, MhoEstimations};
use estimation25_lib::parse::InputOverrides;
use estimation25_lib::reconcile::{Diagnosis, Reconciled, Source};
use estimation25_lib::sync::{Mode, SyncReport, Transport};
use serde::{Deserialize, Serialize};
use tracing::info;

/// What the plan stage learnt about a run's sources, kept in DynamoDB for its last part and the
/// "Voir le détail" button.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiReport {
    pub town_id: i64,
    /// The run's overrides, the town's applied (`InputOverrides::for_town`).
    pub overrides: InputOverrides,
    pub reconciled: Reconciled,
    /// Gest'Hordes was asked for (the caller's own town).
    pub gesthordes: bool,
    /// A source that could not be read, and why: the other one's readings are used alone.
    pub unread: Option<(Source, String)>,
    /// The caller's sync mode.
    pub sync: Mode,
}

/// Issues a result lists; the rest are behind "Voir le détail".
const MAX_ISSUES: usize = 6;

/// Discord's limits on the embeds of one message.
const MAX_EMBEDS: usize = 10;
const MAX_EMBED_DESCRIPTION: usize = 4096;
const MAX_EMBEDS_TEXT: usize = 6000;

/// `text` with its first letter in upper case.
#[must_use]
pub fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

impl ApiReport {
    /// Both sources were read: the comparison means something.
    #[must_use]
    pub fn compared(&self) -> bool {
        self.gesthordes && self.unread.is_none()
    }

    /// What the result says about the sources: what was read, then the issues.
    #[must_use]
    pub fn sources_section(&self) -> String {
        let mut out = Vec::new();
        if let Some((source, reason)) = &self.unread {
            out.push(format!(
                "-# ⚠️ {source} injoignable — relevés {} seuls ({reason})",
                source.other()
            ));
        } else if self.gesthordes {
            let (used, mho, gh, common) = self.reconciled.counts();
            out.push(format!(
                "-# Relevés : {used} (MHO {mho}, Gest'Hordes {gh}, en commun {common})"
            ));
        }
        let issues = &self.reconciled.issues;
        if !issues.is_empty() {
            out.push("⚠️ **Écarts**".to_string());
            out.extend(issues.iter().take(MAX_ISSUES).map(|i| format!("-# {i}")));
            if issues.len() > MAX_ISSUES {
                let more = issues.len() - MAX_ISSUES;
                let where_ = if self.compared() {
                    " : Voir le détail"
                } else {
                    ""
                };
                out.push(format!("-# … et {more} autres{where_}"));
            }
        }
        out.join("\n")
    }

    /// The sync lines of a result, `None` when there is nothing to tell: sync off, or nothing
    /// to give either source.
    #[must_use]
    pub fn sync_section(&self, report: &SyncReport) -> Option<String> {
        let nothing_planned = self.reconciled.sync.is_empty();
        match report {
            SyncReport::Off => None,
            SyncReport::Held(_) | SyncReport::Done { .. } if nothing_planned => None,
            report => Some(report.to_string()),
        }
    }

    /// The result of a run whose readings matched no seed, once the diagnosis is known.
    #[must_use]
    pub fn diagnosis_message(&self, diagnosis: Diagnosis) -> String {
        let sources = self.sources_section();
        let mut out = format!("❌ {}", capitalize(&diagnosis.to_string()));
        if !sources.is_empty() {
            out.push('\n');
            out.push_str(&sources);
        }
        out
    }

    /// The "Voir le détail" answer: every issue, then one table per sheet (as embeds, which
    /// hold more text than a message).
    #[must_use]
    pub fn detail(&self) -> (String, Vec<serde_json::Value>) {
        let mut content = format!(
            "**Relevés de la ville {} pour l'attaque du J{}**",
            self.town_id, self.reconciled.attack_day
        );
        for issue in &self.reconciled.issues {
            content.push_str(&format!("\n-# ⚠️ {issue}"));
        }
        content.push_str("\n-# ✓ : identiques · seul → : copié vers l'autre source à la synchro");

        let mut embeds = Vec::new();
        let mut room = MAX_EMBEDS_TEXT;
        for sheet in self.reconciled.sheets().into_iter().take(MAX_EMBEDS) {
            let title = capitalize(&sheet.to_string());
            // The code block's fences and the "…" line.
            let fences = "```\n```".len() + "…\n".len();
            let Some(budget) = room
                .checked_sub(title.len() + fences)
                .map(|b| b.min(MAX_EMBED_DESCRIPTION - fences))
            else {
                break;
            };
            let mut table = String::new();
            for line in self.reconciled.sheet_table(sheet).lines() {
                if table.len() + line.len() + 1 > budget {
                    table.push_str("…\n");
                    break;
                }
                table.push_str(line);
                table.push('\n');
            }
            let description = format!("```\n{table}```");
            room -= title.len() + description.len();
            embeds.push(serde_json::json!({ "title": title, "description": description }));
        }
        (content, embeds)
    }
}

const MHO: &str = "MyHordes Optimizer";
const GH: &str = "Gest'Hordes";

/// Sends `request`, returning the body of a success. The errors never hold the request's body,
/// which may carry the user's key.
async fn send(request: reqwest::RequestBuilder, what: &str) -> Result<String, String> {
    let response = request
        .send()
        .await
        .map_err(|e| format!("{what} injoignable : {}", e.without_url()))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| format!("réponse de {what} illisible : {}", e.without_url()))?;
    if status.is_success() {
        Ok(body)
    } else {
        Err(format!("{what} a répondu {status}"))
    }
}

/// Error of a Gest'Hordes call answered with `status`: GH's own message when the body is one of
/// its envelopes, else what the body looks like (an HTML page is usually an anti-bot wall).
fn gh_failure(status: reqwest::StatusCode, server: &str, body: &str) -> String {
    let code = status.as_u16();
    match gh::read_from_json(body) {
        Err(
            e @ GhError::Failed {
                status: Some(_), ..
            },
        ) => e.to_string(),
        Err(e @ (GhError::Refused(_) | GhError::Failed { .. })) => format!("{e} (HTTP {code})"),
        _ if body.trim_start().starts_with('<') => {
            let by = if server.to_lowercase().contains("cloudflare") {
                " de Cloudflare"
            } else {
                ""
            };
            format!("{GH} a répondu {status} : page HTML{by}, protection anti-robot ?")
        }
        _ => format!("{GH} a répondu {status}"),
    }
}

/// The calls to MyHordes Optimizer (town `town_id`) and Gest'Hordes (with `user_key`, the
/// caller's own town).
pub struct HttpTransport<'a> {
    pub http: &'a reqwest::Client,
    pub town_id: i64,
    pub user_key: Option<String>,
}

impl HttpTransport<'_> {
    async fn get_mho_body(&self, day: i64) -> Result<String, String> {
        let (header, origin) = mho::ORIGIN_HEADER;
        let request = self
            .http
            .get(mho::estimations_url(day, self.town_id))
            .header(header, origin);
        send(request, MHO).await
    }

    async fn post_gh(
        &self,
        url: String,
        body: impl FnOnce(&str) -> String,
    ) -> Result<String, String> {
        let key = self
            .user_key
            .as_deref()
            .ok_or("clé MyHordes introuvable : enregistrez-la avec `/register-key`")?;
        let response = self
            .http
            .post(url)
            .header(gh::SOURCE_HEADER, gh::SOURCE_VALUE)
            .header("Content-Type", "application/json")
            .body(body(key))
            .send()
            .await
            .map_err(|e| format!("{GH} injoignable : {}", e.without_url()))?;
        let status = response.status();
        let server = response
            .headers()
            .get("server")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let text = response
            .text()
            .await
            .map_err(|e| format!("réponse de {GH} illisible : {}", e.without_url()))?;
        if status.is_success() {
            return Ok(text);
        }
        // The key never goes to the logs, even if GH echoed it.
        let excerpt: String = text.replace(key, "***").chars().take(300).collect();
        info!("Gest'Hordes answered {status} (server {server:?}): {excerpt}");
        Err(gh_failure(status, &server, &text))
    }

    /// What the watchtower showed on `day` according to MyHordes Optimizer (`None` before day 1).
    ///
    /// # Errors
    ///
    /// A message for the user.
    pub async fn mho_payload(&self, day: i64) -> Result<Option<MhoEstimations>, String> {
        if day < 1 {
            return Ok(None);
        }
        let body = self.get_mho_body(day).await?;
        MhoEstimations::from_json(&body)
            .map(Some)
            .map_err(|e| format!("réponse de {MHO} inattendue : {e}"))
    }

    /// The caller's watchtower page on Gest'Hordes.
    ///
    /// # Errors
    ///
    /// A message for the user.
    pub async fn gh_state(&self) -> Result<GhTdg, String> {
        let body = self.post_gh(gh::read_url(), gh::read_body).await?;
        gh::read_from_json(&body).map_err(|e| e.to_string())
    }
}

impl Transport for HttpTransport<'_> {
    async fn get_mho(&mut self, day: i64) -> Result<String, String> {
        self.get_mho_body(day).await
    }

    async fn post_mho(&mut self, body: String) -> Result<(), String> {
        let (header, origin) = mho::ORIGIN_HEADER;
        let request = self
            .http
            .post(mho::post_url(self.town_id))
            .header(header, origin)
            .header("Content-Type", "application/json")
            .body(body);
        send(request, MHO).await.map(drop)
    }

    async fn read_gh(&mut self) -> Result<String, String> {
        self.post_gh(gh::read_url(), gh::read_body).await
    }

    async fn write_gh(
        &mut self,
        jour: i64,
        tdg: Option<Reading>,
        planif: Option<Reading>,
    ) -> Result<String, String> {
        self.post_gh(gh::write_url(), |key| {
            gh::write_body(key, jour, tdg, planif)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use estimation25_lib::gh::GhLine;
    use estimation25_lib::reconcile::{Sheet, reconcile};
    use estimation25_lib::sync::TargetReport;

    fn r(pct: u32, min: i64, max: i64) -> Reading {
        Reading { pct, min, max }
    }

    fn mho_day(day: i64, estim: &[Reading]) -> MhoEstimations {
        let body = serde_json::json!({ "day": day, "estim": {}, "planif": {} }).to_string();
        MhoEstimations::from_json(&body)
            .unwrap()
            .with_added(estim, &[])
            .unwrap()
    }

    fn gh_day(jour: i64, tdg: &[Reading]) -> GhTdg {
        GhTdg {
            jour,
            a_jour: true,
            hard: false,
            tdg: tdg.iter().copied().map(GhLine::from).collect(),
            planif: Vec::new(),
            planif_veille: Vec::new(),
        }
    }

    /// J17: MHO and GH agree on 42 % and 50 %, disagree on 46 %, and each has one of its own.
    fn report() -> ApiReport {
        let (r42, r50) = (r(42, 3712, 4507), r(50, 3740, 4472));
        let attack = mho_day(17, &[r42, r(46, 3712, 4494), r50, r(58, 3763, 4449)]);
        let gh = gh_day(17, &[r42, r(46, 3700, 4494), r50, r(63, 3791, 4449)]);
        let overrides = InputOverrides::default();
        ApiReport {
            town_id: 8084,
            reconciled: reconcile(17, Some(&attack), None, Some(&gh), &overrides),
            overrides,
            gesthordes: true,
            unread: None,
            sync: Mode::Dry,
        }
    }

    #[test]
    fn test_sources_section() {
        assert_eq!(
            report().sources_section(),
            "-# Relevés : 5 (MHO 4, Gest'Hordes 4, en commun 2)\n\
             ⚠️ **Écarts**\n\
             -# 46 % (tour de guet J17) : MHO 3712 - 4494 ≠ GH 3700 - 4494 — Gest'Hordes \
             incohérent avec les autres pourcentages"
        );
        let unread = ApiReport {
            unread: Some((Source::Gh, "Gest'Hordes a répondu 502 Bad Gateway".into())),
            ..report()
        };
        assert!(unread.sources_section().starts_with(
            "-# ⚠️ Gest'Hordes injoignable — relevés MHO seuls \
             (Gest'Hordes a répondu 502 Bad Gateway)\n"
        ));
    }

    #[test]
    fn test_sync_section_only_when_something_to_give() {
        let report = report();
        let planned = |to_gh| TargetReport {
            planned: to_gh,
            simulated: true,
            ..TargetReport::default()
        };
        let done = SyncReport::Done {
            mho: planned(report.reconciled.sync.to_mho.clone()),
            gh: planned(report.reconciled.sync.to_gh.clone()),
        };
        assert_eq!(
            report.sync_section(&done).as_deref(),
            // GH is blamed for 46 %: its 63 % isn't copied to MHO.
            Some("🔄 Gest'Hordes (simulation) : 1 relevé à ajouter (tour de guet J17 : 58 %)")
        );
        assert_eq!(report.sync_section(&SyncReport::Off), None);
        let nothing = ApiReport {
            reconciled: Reconciled {
                sync: Default::default(),
                ..report.reconciled.clone()
            },
            ..report.clone()
        };
        let held = SyncReport::Held(Diagnosis::Consistent { runs: 3 });
        assert_eq!(nothing.sync_section(&held), None);
        assert!(report.sync_section(&held).is_some());
    }

    #[test]
    fn test_diagnosis_message() {
        let message = report().diagnosis_message(Diagnosis::Inconsistent);
        assert!(message.starts_with(
            "❌ Aucune seed ne reproduit ces relevés : vérifiez les relevés, le jour et les âmes \
             rouges. Synchro annulée.\n-# Relevés : 5"
        ));
    }

    #[test]
    fn test_detail_tables_fit_in_embeds() {
        let (content, embeds) = report().detail();
        assert!(
            content.starts_with("**Relevés de la ville 8084 pour l'attaque du J17**\n-# ⚠️ 46 %")
        );
        assert_eq!(embeds.len(), 1);
        assert_eq!(embeds[0]["title"], "Tour de guet J17");
        let table = embeds[0]["description"].as_str().unwrap();
        assert!(table.starts_with("```\n%   MHO          GH           Statut\n42  3712 - 4507"));
        assert!(table.ends_with("63  —            3791 - 4449  GH seul\n```"));

        // A full day on four sheets stays within Discord's limits.
        let full: Vec<Reading> = (0..=24u32)
            .map(|n| {
                r(
                    (n * 100 + 12) / 24,
                    3000 + i64::from(n),
                    5000 - i64::from(n),
                )
            })
            .collect();
        let mut big = report();
        big.reconciled.lines = [16, 17]
            .into_iter()
            .flat_map(|day| [Sheet::watchtower(day), Sheet::planner(day)])
            .flat_map(|sheet| {
                full.iter()
                    .map(move |&reading| estimation25_lib::reconcile::Line {
                        sheet,
                        pct: reading.pct,
                        mho: Some(reading),
                        gh: Some(reading),
                        status: estimation25_lib::reconcile::Status::Agree,
                        used: Some(reading),
                    })
            })
            .collect();
        let (_, embeds) = big.detail();
        let text: usize = embeds
            .iter()
            .map(|e| e["title"].as_str().unwrap().len() + e["description"].as_str().unwrap().len())
            .sum();
        assert!(text <= MAX_EMBEDS_TEXT, "{text}");
        assert!(
            embeds
                .iter()
                .all(|e| e["description"].as_str().unwrap().ends_with("```"))
        );
    }

    #[test]
    fn test_gh_failure_tells_why() {
        let forbidden = reqwest::StatusCode::FORBIDDEN;
        let failed = r#"{"success":false,"status":403,"message":"Clé invalide"}"#;
        assert_eq!(
            gh_failure(forbidden, "nginx", failed),
            "Gest'Hordes a répondu 403 : Clé invalide"
        );
        let refused = r#"{"retour":0,"lib":"Utilisateur inconnu"}"#;
        assert_eq!(
            gh_failure(forbidden, "nginx", refused),
            "Gest'Hordes a refusé la requête : Utilisateur inconnu (HTTP 403)"
        );
        assert_eq!(
            gh_failure(
                forbidden,
                "cloudflare",
                "<!DOCTYPE html><title>Just a moment"
            ),
            "Gest'Hordes a répondu 403 Forbidden : page HTML de Cloudflare, protection anti-robot ?"
        );
        assert_eq!(
            gh_failure(forbidden, "", ""),
            "Gest'Hordes a répondu 403 Forbidden"
        );
    }

    #[test]
    fn test_report_survives_json() {
        let report = ApiReport {
            unread: Some((Source::Mho, "MyHordes Optimizer injoignable".into())),
            ..report()
        };
        let json = serde_json::to_string(&report).unwrap();
        assert_eq!(serde_json::from_str::<ApiReport>(&json).unwrap(), report);
    }
}
