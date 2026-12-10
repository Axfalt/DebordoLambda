//! Writing the readings each source lacks (the reconciliation's [`SyncPlan`]), once the
//! reconciled readings solve the seed ([`Diagnosis::allows_sync`]).
//!
//! A reading is only written where its target still holds no entry: each target is read again
//! right before writing, and again after writing to check what landed. The first surprise (a
//! failed call, a reading missing after the write, MHO losing a reading it held, Gest'Hordes
//! deleting an entry) stops the writes to that target. A call that failed is never retried: its
//! outcome is unknown. HTTP is left to the caller's [`Transport`].
//!
//! [`SyncPlan`]: crate::reconcile::SyncPlan

use crate::gh::{self, GhLine, GhTdg};
use crate::inference::Reading;
use crate::mho::MhoEstimations;
use crate::reconcile::{Diagnosis, Kind, Reconciled, Sheet, Source, nested};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::str::FromStr;
use std::task::{Context, Poll, Waker};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Mode {
    /// No sync, not even reported.
    Off,
    /// Reports what would be written, writes nothing.
    #[default]
    Dry,
    /// Writes.
    On,
}

impl FromStr for Mode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_lowercase().as_str() {
            "off" | "non" => Ok(Mode::Off),
            "dry" | "simulation" => Ok(Mode::Dry),
            "on" | "oui" => Ok(Mode::On),
            other => Err(format!(
                "mode de synchro inconnu : {other} (off, dry ou on)"
            )),
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Mode::Off => "off",
            Mode::Dry => "dry",
            Mode::On => "on",
        })
    }
}

/// MHO's maintainer hasn't approved writes from Debordo yet: until then they stay simulated, even
/// in [`Mode::On`].
pub const MHO_WRITES_ALLOWED: bool = false;

/// The HTTP calls of a sync. Errors are messages for the user, in French.
pub trait Transport {
    /// Body of `GET` [`estimations_url`](crate::mho::estimations_url) of `day`.
    fn get_mho(&mut self, day: i64) -> impl Future<Output = Result<String, String>> + Send;

    /// `POST` of `body`, a whole payload, to [`post_url`](crate::mho::post_url).
    fn post_mho(&mut self, body: String) -> impl Future<Output = Result<(), String>> + Send;

    /// Body of the response to [`read_body`](crate::gh::read_body) on
    /// [`READ_PATH`](crate::gh::READ_PATH).
    fn read_gh(&mut self) -> impl Future<Output = Result<String, String>> + Send;

    /// Body of the response to [`write_body`](crate::gh::write_body) on
    /// [`WRITE_PATH`](crate::gh::WRITE_PATH).
    fn write_gh(
        &mut self,
        jour: i64,
        tdg: Option<Reading>,
        planif: Option<Reading>,
    ) -> impl Future<Output = Result<String, String>> + Send;
}

/// Runs a sync whose [`Transport`] never waits, its calls being blocking (the CLI).
///
/// # Panics
///
/// If the future waits.
pub fn run_blocking<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("run_blocking: the transport waited"),
    }
}

/// What stopped the writes to one target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncError {
    /// A call failed (the transport's message). Whether a write went through is unknown.
    Call(String),
    /// A response the sync can't read.
    Unexpected(String),
    /// Gest'Hordes's lists are no longer those of its current day.
    GhStale,
    /// Gest'Hordes moved to another day.
    GhDayChanged(i64),
    /// Gest'Hordes deleted these entries, which contradicted a written reading.
    Deleted(Vec<(Sheet, GhLine)>),
    /// Read again after the write, the target lacks these readings.
    Missing(Vec<(Sheet, Reading)>),
    /// Read again after the write, MHO no longer holds these readings as before.
    Changed(Vec<(Sheet, Reading)>),
}

/// What happened to one target.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetReport {
    /// Readings the reconciliation gives this target.
    pub planned: Vec<(Sheet, Reading)>,
    /// Nothing was sent: [`Mode::Dry`], or writes not allowed (`locked`).
    pub simulated: bool,
    /// [`Mode::On`] was asked, but this target's writes aren't allowed yet.
    pub locked: bool,
    /// Written, and found by reading the target again.
    pub written: Vec<(Sheet, Reading)>,
    /// Not written: the target got another entry at that percentage in the meantime.
    pub refused: Vec<(Sheet, Reading)>,
    /// Not written to Gest'Hordes: it holds a reading of that sheet this one doesn't nest with,
    /// which it would delete.
    pub contradicting: Vec<(Sheet, Reading)>,
    pub error: Option<SyncError>,
}

impl TargetReport {
    fn new(planned: &[(Sheet, Reading)], mode: Mode, allowed: bool) -> Self {
        let locked = mode == Mode::On && !allowed;
        TargetReport {
            planned: planned.to_vec(),
            simulated: mode != Mode::On || locked,
            locked,
            ..TargetReport::default()
        }
    }
}

// One report per sync: its size doesn't matter.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncReport {
    /// [`Mode::Off`].
    Off,
    /// The readings don't solve the seed: nothing is written.
    Held(Diagnosis),
    Done {
        mho: TargetReport,
        gh: TargetReport,
    },
}

/// Gives each source the readings it lacks, as `rec.sync` plans, if `diagnosis` allows it. MHO
/// is only simulated until [`MHO_WRITES_ALLOWED`].
pub async fn sync<T: Transport>(
    rec: &Reconciled,
    diagnosis: Diagnosis,
    mode: Mode,
    transport: &mut T,
) -> SyncReport {
    sync_with(rec, diagnosis, mode, MHO_WRITES_ALLOWED, transport).await
}

async fn sync_with<T: Transport>(
    rec: &Reconciled,
    diagnosis: Diagnosis,
    mode: Mode,
    mho_allowed: bool,
    transport: &mut T,
) -> SyncReport {
    if mode == Mode::Off {
        return SyncReport::Off;
    }
    if !diagnosis.allows_sync() {
        return SyncReport::Held(diagnosis);
    }
    let mut mho = TargetReport::new(&rec.sync.to_mho, mode, mho_allowed);
    let mut gh = TargetReport::new(&rec.sync.to_gh, mode, true);
    if !mho.simulated
        && let Err(e) = write_mho(transport, &mut mho).await
    {
        mho.error = Some(e);
    }
    if !gh.simulated
        && let Err(e) = write_gh(transport, &mut gh).await
    {
        gh.error = Some(e);
    }
    SyncReport::Done { mho, gh }
}

fn unexpected(source: Source, e: impl fmt::Display) -> SyncError {
    SyncError::Unexpected(format!("réponse de {source} inattendue : {e}"))
}

async fn read_mho<T: Transport>(transport: &mut T, day: i64) -> Result<MhoEstimations, SyncError> {
    let body = transport.get_mho(day).await.map_err(SyncError::Call)?;
    let payload = MhoEstimations::from_json(&body).map_err(|e| unexpected(Source::Mho, e))?;
    if payload.day != day {
        return Err(unexpected(
            Source::Mho,
            format!("J{} au lieu du J{day}", payload.day),
        ));
    }
    Ok(payload)
}

/// Readings of a payload of `day`, with their sheet.
fn mho_readings(payload: &MhoEstimations, day: i64) -> Vec<(Sheet, Reading)> {
    let today = payload.today().into_iter();
    let planner = payload.planner().into_iter();
    today
        .map(|r| (Sheet::watchtower(day), r))
        .chain(planner.map(|r| (Sheet::planner(day), r)))
        .collect()
}

fn held(readings: &[(Sheet, Reading)], sheet: Sheet, pct: u32) -> Option<Reading> {
    readings
        .iter()
        .find(|(s, r)| *s == sheet && r.pct == pct)
        .map(|&(_, r)| r)
}

async fn write_mho<T: Transport>(
    transport: &mut T,
    report: &mut TargetReport,
) -> Result<(), SyncError> {
    // One payload per day: a sheet's day is its payload's.
    let mut by_day: BTreeMap<i64, Vec<(Sheet, Reading)>> = BTreeMap::new();
    for &(sheet, reading) in &report.planned {
        by_day.entry(sheet.day).or_default().push((sheet, reading));
    }
    for (day, readings) in by_day {
        let before = read_mho(transport, day).await?;
        let held_before = mho_readings(&before, day);
        let mut todo = Vec::new();
        for (sheet, reading) in readings {
            match held(&held_before, sheet, reading.pct) {
                None => todo.push((sheet, reading)),
                // Added by someone else in the meantime.
                Some(existing) if existing == reading => {}
                Some(_) => report.refused.push((sheet, reading)),
            }
        }
        if todo.is_empty() {
            continue;
        }
        let of_kind = |kind: Kind| -> Vec<Reading> {
            todo.iter()
                .filter(|(s, _)| s.kind == kind)
                .map(|&(_, r)| r)
                .collect()
        };
        let payload = before
            .with_added(&of_kind(Kind::Watchtower), &of_kind(Kind::Planner))
            .map_err(|e| unexpected(Source::Mho, e))?;
        let posted = transport.post_mho(payload.to_json()).await;
        // Read again even when the call failed: it may have gone through.
        let held_after = mho_readings(&read_mho(transport, day).await?, day);
        let (written, missing): (Vec<_>, Vec<_>) = todo
            .into_iter()
            .partition(|&(s, r)| held(&held_after, s, r.pct) == Some(r));
        report.written.extend(written);
        posted.map_err(SyncError::Call)?;
        let changed: Vec<_> = held_before
            .into_iter()
            .filter(|&(s, r)| held(&held_after, s, r.pct) != Some(r))
            .collect();
        if !changed.is_empty() {
            return Err(SyncError::Changed(changed));
        }
        if !missing.is_empty() {
            return Err(SyncError::Missing(missing));
        }
    }
    Ok(())
}

fn check_day(state: &GhTdg, jour: i64) -> Result<(), SyncError> {
    if !state.a_jour {
        Err(SyncError::GhStale)
    } else if state.jour != jour {
        Err(SyncError::GhDayChanged(state.jour))
    } else {
        Ok(())
    }
}

fn gh_lines(state: &GhTdg, kind: Kind) -> &[GhLine] {
    match kind {
        Kind::Watchtower => &state.tdg,
        Kind::Planner => &state.planif,
    }
}

async fn write_gh<T: Transport>(
    transport: &mut T,
    report: &mut TargetReport,
) -> Result<(), SyncError> {
    // GH only gets its current day: every sheet planned for it is of that day.
    let Some(&(first, _)) = report.planned.first() else {
        return Ok(());
    };
    let jour = first.day;
    let body = transport.read_gh().await.map_err(SyncError::Call)?;
    let state = gh::read_from_json(&body).map_err(|e| unexpected(Source::Gh, e))?;
    check_day(&state, jour)?;

    let (mut tdg, mut planif) = (Vec::new(), Vec::new());
    for &(sheet, reading) in &report.planned {
        let mut same_pct = gh_lines(&state, sheet.kind)
            .iter()
            .filter(|l| l.val_pourcentage == reading.pct)
            .peekable();
        if same_pct.peek().is_some() {
            if !same_pct.all(|l| l.reading() == Some(reading)) {
                report.refused.push((sheet, reading));
            }
            continue;
        }
        // GH deletes the entries a write contradicts ("le jeu fait foi").
        let contradicts = gh_lines(&state, sheet.kind)
            .iter()
            .filter_map(GhLine::reading)
            .any(|held| !nested(&held, &reading));
        if contradicts {
            report.contradicting.push((sheet, reading));
            continue;
        }
        match sheet.kind {
            Kind::Watchtower => tdg.push(reading),
            Kind::Planner => planif.push(reading),
        }
    }

    // One watchtower and one J+1 reading per call.
    for i in 0..tdg.len().max(planif.len()) {
        let sent = [
            (Sheet::watchtower(jour), tdg.get(i).copied()),
            (Sheet::planner(jour), planif.get(i).copied()),
        ];
        let body = transport
            .write_gh(jour, sent[0].1, sent[1].1)
            .await
            .map_err(SyncError::Call)?;
        let result = gh::write_from_json(&body).map_err(|e| unexpected(Source::Gh, e))?;
        let mut missing = Vec::new();
        for (sheet, reading) in sent {
            let Some(reading) = reading else { continue };
            let landed = gh_lines(&result.state, sheet.kind)
                .iter()
                .any(|l| l.reading() == Some(reading));
            if landed {
                report.written.push((sheet, reading));
            } else {
                missing.push((sheet, reading));
            }
        }
        let deleted: Vec<(Sheet, GhLine)> = (result.deleted_tdg.iter())
            .map(|&l| (Sheet::watchtower(jour), l))
            .chain(
                result
                    .deleted_planif
                    .iter()
                    .map(|&l| (Sheet::planner(jour), l)),
            )
            .collect();
        if !deleted.is_empty() {
            return Err(SyncError::Deleted(deleted));
        }
        if !missing.is_empty() {
            return Err(SyncError::Missing(missing));
        }
    }
    Ok(())
}

/// `n relevé` / `n relevés` followed by `suffix`, agreeing in number (`ajouté` → `ajoutés`).
fn count(n: usize, suffix: &str) -> String {
    let s = if n > 1 { "s" } else { "" };
    match suffix {
        "à ajouter" => format!("{n} relevé{s} à ajouter"),
        _ => format!("{n} relevé{s} {suffix}{s}"),
    }
}

/// `tour de guet J17 : 42 %, 46 % ; planificateur J17 : 0 %`.
fn percentages(readings: &[(Sheet, Reading)]) -> String {
    let mut by_sheet: BTreeMap<Sheet, Vec<u32>> = BTreeMap::new();
    for &(sheet, r) in readings {
        by_sheet.entry(sheet).or_default().push(r.pct);
    }
    by_sheet
        .into_iter()
        .map(|(sheet, pcts)| {
            let pcts: Vec<String> = pcts.iter().map(|p| format!("{p} %")).collect();
            format!("{sheet} : {}", pcts.join(", "))
        })
        .collect::<Vec<_>>()
        .join(" ; ")
}

/// `42 % (tour de guet J17) 3700 - 4507, …`.
fn values(readings: impl Iterator<Item = (Sheet, Option<i64>, Option<i64>, u32)>) -> String {
    let bound = |v: Option<i64>| v.map_or_else(|| "?".to_string(), |v| v.to_string());
    readings
        .map(|(sheet, min, max, pct)| format!("{pct} % ({sheet}) {} - {}", bound(min), bound(max)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn reading_values(readings: &[(Sheet, Reading)]) -> String {
    values(
        readings
            .iter()
            .map(|&(s, r)| (s, Some(r.min), Some(r.max), r.pct)),
    )
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncError::Call(e) | SyncError::Unexpected(e) => f.write_str(e),
            SyncError::GhStale => f.write_str("Gest'Hordes n'est plus à jour"),
            SyncError::GhDayChanged(day) => write!(f, "Gest'Hordes est passé au J{day}"),
            SyncError::Deleted(lines) => write!(
                f,
                "Gest'Hordes a supprimé des relevés contredits par l'écriture, à vérifier : {}",
                values(lines.iter().map(|&(s, l)| (
                    s,
                    l.min_estim,
                    l.max_estim,
                    l.val_pourcentage
                )))
            ),
            SyncError::Missing(readings) => write!(
                f,
                "relu après l'écriture, il manque : {}",
                reading_values(readings)
            ),
            SyncError::Changed(readings) => write!(
                f,
                "relu après l'écriture, ces relevés ont changé : {}",
                reading_values(readings)
            ),
        }
    }
}

impl TargetReport {
    fn write_to(&self, f: &mut fmt::Formatter<'_>, source: Source) -> fmt::Result {
        if self.simulated {
            write!(
                f,
                "🔄 {source} (simulation) : {} ({})",
                count(self.planned.len(), "à ajouter"),
                percentages(&self.planned)
            )?;
            if self.locked {
                f.write_str(" — écriture pas encore autorisée")?;
            }
            return Ok(());
        }
        if self.written.is_empty() {
            write!(f, "🔄 {source} : aucun relevé ajouté")?;
        } else {
            write!(
                f,
                "🔄 {source} : {} ({})",
                count(self.written.len(), "ajouté"),
                percentages(&self.written)
            )?;
        }
        if !self.refused.is_empty() {
            write!(
                f,
                "\n-# {} : {source} a entre-temps un autre relevé à ce pourcentage ({})",
                count(self.refused.len(), "ignoré"),
                reading_values(&self.refused)
            )?;
        }
        if !self.contradicting.is_empty() {
            write!(
                f,
                "\n-# {}, pour éviter que {source} ne supprime des relevés incohérents ({})",
                count(self.contradicting.len(), "non écrit"),
                reading_values(&self.contradicting)
            )?;
        }
        if let Some(e) = &self.error {
            write!(f, "\n⚠️ {source} : synchro arrêtée, {e}")?;
        }
        Ok(())
    }
}

impl fmt::Display for SyncReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncReport::Off => f.write_str("🔄 Synchro désactivée."),
            SyncReport::Held(diagnosis) => write!(f, "🔄 {diagnosis}"),
            SyncReport::Done { mho, gh } => {
                let targets: Vec<_> = [(mho, Source::Mho), (gh, Source::Gh)]
                    .into_iter()
                    .filter(|(t, _)| !t.planned.is_empty())
                    .collect();
                if targets.is_empty() {
                    return f.write_str("🔄 Synchro : rien à ajouter.");
                }
                for (i, (target, source)) in targets.into_iter().enumerate() {
                    if i > 0 {
                        f.write_str("\n")?;
                    }
                    target.write_to(f, source)?;
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::{InputOverrides, parse_text};
    use crate::reconcile::reconcile;
    use serde_json::{Value, json};

    const J17: &str = include_str!("../tests/data/j17_real_attack_4115_red_soul.txt");

    fn r(pct: u32, min: i64, max: i64) -> Reading {
        Reading { pct, min, max }
    }

    fn mho_payload(day: i64, estim: &[Reading], planif: &[Reading]) -> MhoEstimations {
        let body = json!({ "day": day, "estim": {}, "planif": {}, "estimSouls": { "_33": 1 } });
        MhoEstimations::from_json(&body.to_string())
            .unwrap()
            .with_added(estim, planif)
            .unwrap()
    }

    fn lines_json(lines: &[GhLine]) -> Value {
        lines
            .iter()
            .map(|l| {
                json!({ "valPourcentage": l.val_pourcentage, "minEstim": l.min_estim,
                        "maxEstim": l.max_estim })
            })
            .collect()
    }

    fn gh_json(state: &GhTdg) -> Value {
        json!({ "jour": state.jour, "aJour": state.a_jour, "hard": state.hard,
                "tdg": lines_json(&state.tdg), "planif": lines_json(&state.planif),
                "planifVeille": lines_json(&state.planif_veille) })
    }

    fn gh_state(jour: i64, tdg: &[Reading], planif: &[Reading], veille: &[Reading]) -> GhTdg {
        let lines = |rs: &[Reading]| rs.iter().copied().map(GhLine::from).collect();
        GhTdg {
            jour,
            a_jour: true,
            hard: false,
            tdg: lines(tdg),
            planif: lines(planif),
            planif_veille: lines(veille),
        }
    }

    /// MHO and GH in memory, GH deleting the entries at the percentage of a written reading.
    #[derive(Default)]
    struct Fake {
        mho: BTreeMap<i64, MhoEstimations>,
        gh: Option<GhTdg>,
        calls: Vec<String>,
        /// Calls that fail, by name.
        failing: Vec<&'static str>,
        /// Whether a failing `post_mho` still saves the payload.
        post_lands_anyway: bool,
        /// Applied to the MHO payload received by `post_mho` (a concurrent writer).
        on_post: Option<fn(&mut MhoEstimations)>,
        /// Lines GH deletes on its own at each write, as contradicting the reading.
        gh_deletes: Vec<GhLine>,
    }

    impl Fake {
        fn call(&mut self, name: &'static str) -> Result<(), String> {
            self.calls.push(name.to_string());
            if self.failing.contains(&name) {
                Err(format!("{name} injoignable"))
            } else {
                Ok(())
            }
        }
    }

    impl Transport for Fake {
        async fn get_mho(&mut self, day: i64) -> Result<String, String> {
            self.call("get_mho")?;
            let payload = self
                .mho
                .get(&day)
                .cloned()
                .unwrap_or_else(|| mho_payload(day, &[], &[]));
            Ok(payload.to_json())
        }

        async fn post_mho(&mut self, body: String) -> Result<(), String> {
            let failed = self.call("post_mho");
            if failed.is_ok() || self.post_lands_anyway {
                let mut payload = MhoEstimations::from_json(&body).unwrap();
                if let Some(change) = self.on_post {
                    change(&mut payload);
                }
                self.mho.insert(payload.day, payload);
            }
            failed
        }

        async fn read_gh(&mut self) -> Result<String, String> {
            self.call("read_gh")?;
            Ok(json!({ "retour": 1, "data": gh_json(self.gh.as_ref().unwrap()) }).to_string())
        }

        async fn write_gh(
            &mut self,
            jour: i64,
            tdg: Option<Reading>,
            planif: Option<Reading>,
        ) -> Result<String, String> {
            self.call("write_gh")?;
            let deletes = std::mem::take(&mut self.gh_deletes);
            let state = self.gh.as_mut().unwrap();
            assert_eq!(jour, state.jour);
            let (mut deleted_tdg, mut deleted_planif) = (Vec::new(), Vec::new());
            for (lines, reading, deleted) in [
                (&mut state.tdg, tdg, &mut deleted_tdg),
                (&mut state.planif, planif, &mut deleted_planif),
            ] {
                let Some(reading) = reading else { continue };
                lines.retain(|l| {
                    let contradicts = (l.val_pourcentage == reading.pct
                        && l.reading() != Some(reading))
                        || deletes.contains(l);
                    if contradicts {
                        deleted.push(*l);
                    }
                    !contradicts
                });
                if !lines.iter().any(|l| l.reading() == Some(reading)) {
                    lines.push(GhLine::from(reading));
                }
            }
            let data = json!({ "tourDeGuet": gh_json(state),
                               "supprimeesTdg": lines_json(&deleted_tdg),
                               "supprimeesPlanif": lines_json(&deleted_planif) });
            Ok(json!({ "retour": 1, "data": data }).to_string())
        }
    }

    fn j17_overrides() -> InputOverrides {
        InputOverrides {
            red_souls: Some(1),
            ..InputOverrides::default()
        }
    }

    /// The J17 day split between MHO (even watchtower readings, odd J+1 ones) and GH (the rest),
    /// with tomorrow's J+1 readings on GH only.
    fn split_j17() -> Fake {
        let parsed = parse_text(J17);
        let half = |readings: &[Reading], parity: usize| -> Vec<Reading> {
            readings
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 2 == parity)
                .map(|(_, &r)| r)
                .collect()
        };
        let tomorrow = [r(0, 3900, 5000), r(4, 3900, 4980)];
        Fake {
            mho: BTreeMap::from([
                (17, mho_payload(17, &half(&parsed.readings, 0), &[])),
                (16, mho_payload(16, &[], &half(&parsed.planner, 1))),
            ]),
            gh: Some(gh_state(
                17,
                &half(&parsed.readings, 1),
                &tomorrow,
                &half(&parsed.planner, 0),
            )),
            ..Fake::default()
        }
    }

    fn reconcile_fake(fake: &Fake) -> Reconciled {
        reconcile(
            17,
            fake.mho.get(&17),
            fake.mho.get(&16),
            fake.gh.as_ref(),
            &j17_overrides(),
        )
    }

    fn run(fake: &mut Fake, mode: Mode, mho_allowed: bool) -> (Reconciled, SyncReport) {
        let rec = reconcile_fake(fake);
        let report = run_blocking(sync_with(&rec, Diagnosis::Solved, mode, mho_allowed, fake));
        (rec, report)
    }

    fn targets(report: &SyncReport) -> (&TargetReport, &TargetReport) {
        match report {
            SyncReport::Done { mho, gh } => (mho, gh),
            other => panic!("no sync: {other:?}"),
        }
    }

    #[test]
    fn test_sync_gives_each_source_what_it_lacks_once() {
        let mut fake = split_j17();
        let (rec, report) = run(&mut fake, Mode::On, true);
        let (mho, gh) = targets(&report);
        assert_eq!(mho.written, rec.sync.to_mho);
        assert_eq!(gh.written, rec.sync.to_gh);
        assert_eq!((&mho.error, &gh.error), (&None, &None));
        // Tomorrow's J+1 readings went to MHO's J17 payload, souls kept.
        assert_eq!(fake.mho[&17].planner().len(), 2);
        assert_eq!(fake.mho[&17].extra["estimSouls"], json!({ "_33": 1 }));
        // MHO: one read before and one after each payload. GH: one read, then one call per
        // watchtower and J+1 pair.
        let gh_writes = rec.sync.to_gh.len();
        assert_eq!(fake.calls.len(), 2 * 3 + 1 + gh_writes);

        let again = reconcile_fake(&fake);
        assert!(again.sync.is_empty(), "{:?}", again.sync);
        assert_eq!(again.input(&j17_overrides()), rec.input(&j17_overrides()));
        let (_, report) = run(&mut fake, Mode::On, true);
        assert_eq!(report.to_string(), "🔄 Synchro : rien à ajouter.");
    }

    #[test]
    fn test_dry_run_sends_nothing() {
        let mut fake = split_j17();
        let (rec, report) = run(&mut fake, Mode::Dry, true);
        assert!(fake.calls.is_empty());
        let (mho, gh) = targets(&report);
        assert!(mho.simulated && gh.simulated && !mho.locked);
        assert_eq!(mho.planned, rec.sync.to_mho);
        assert_eq!(
            report.to_string(),
            "🔄 MHO (simulation) : 20 relevés à ajouter (planificateur J16 : 0 %, 8 %, 17 %, \
             25 %, 33 %, 42 %, 50 %, 58 %, 75 %, 92 % ; tour de guet J17 : 42 %, 50 %, 58 %, \
             67 %, 75 %, 83 %, 92 %, 100 % ; planificateur J17 : 0 %, 4 %)\n\
             🔄 Gest'Hordes (simulation) : 8 relevés à ajouter (tour de guet J17 : 33 %, 46 %, \
             54 %, 63 %, 71 %, 79 %, 88 %, 96 %)"
        );
    }

    #[test]
    fn test_mho_stays_simulated_until_allowed() {
        let mut fake = split_j17();
        let (_, report) = run(&mut fake, Mode::On, false);
        let (mho, gh) = targets(&report);
        assert!(mho.simulated && mho.locked && mho.written.is_empty());
        assert!(!gh.simulated && !gh.written.is_empty());
        assert!(fake.calls.iter().all(|c| c.ends_with("_gh")));
        assert!(
            report
                .to_string()
                .contains(" — écriture pas encore autorisée\n")
        );
    }

    #[test]
    fn test_off_and_unsolved_seeds_write_nothing() {
        let mut fake = split_j17();
        let rec = reconcile_fake(&fake);
        let off = run_blocking(sync(&rec, Diagnosis::Solved, Mode::Off, &mut fake));
        assert_eq!(off, SyncReport::Off);
        let unsolved = Diagnosis::Consistent { runs: 3 };
        let held = run_blocking(sync_with(&rec, unsolved, Mode::On, true, &mut fake));
        assert_eq!(held, SyncReport::Held(unsolved));
        assert_eq!(
            held.to_string(),
            "🔄 3 runs compatibles, seed pas encore trouvée : pas de synchro."
        );
        assert!(fake.calls.is_empty());
    }

    /// GH got another 33 % in the meantime: it isn't written over, the rest is written.
    #[test]
    fn test_entry_added_in_the_meantime_is_not_written_over() {
        let mut fake = split_j17();
        let rec = reconcile_fake(&fake);
        let other = r(33, 3666, 4554);
        fake.gh.as_mut().unwrap().tdg.push(GhLine::from(other));
        let report = run_blocking(sync_with(
            &rec,
            Diagnosis::Solved,
            Mode::On,
            false,
            &mut fake,
        ));
        let (_, gh) = targets(&report);
        let sheet = Sheet::watchtower(17);
        assert_eq!(gh.refused, vec![(sheet, r(33, 3666, 4555))]);
        assert_eq!(gh.written.len(), rec.sync.to_gh.len() - 1);
        assert_eq!(gh.error, None);
        let held = &fake.gh.as_ref().unwrap().tdg;
        assert!(held.contains(&GhLine::from(other)));
        assert!(report.to_string().contains(
            "\n-# 1 relevé ignoré : Gest'Hordes a entre-temps un autre relevé à ce pourcentage \
             (33 % (tour de guet J17) 3666 - 4555)"
        ));
    }

    /// GH holds a wrong reading (its min too low): the readings below its percentage would make
    /// GH delete it, so they aren't written; the ones above nest with it and are.
    #[test]
    fn test_reading_gh_would_delete_for_is_not_written() {
        let mut fake = split_j17();
        let rec = reconcile_fake(&fake);
        let wrong = &mut fake.gh.as_mut().unwrap().tdg[3];
        let pct = wrong.val_pourcentage;
        wrong.min_estim = wrong.min_estim.map(|min| min - 500);
        let report = run_blocking(sync_with(
            &rec,
            Diagnosis::Solved,
            Mode::On,
            false,
            &mut fake,
        ));
        let (_, gh) = targets(&report);
        let (below, above): (Vec<_>, Vec<_>) =
            rec.sync.to_gh.iter().partition(|(_, r)| r.pct < pct);
        assert!(!below.is_empty() && !above.is_empty());
        assert_eq!(
            (gh.contradicting.clone(), gh.written.clone()),
            (below, above)
        );
        assert_eq!(gh.error, None);
        assert!(report.to_string().contains(
            "relevés non écrits, pour éviter que Gest'Hordes ne supprime des relevés incohérents \
             (33 % (tour de guet J17)"
        ));
    }

    #[test]
    fn test_gh_deleting_an_entry_stops_its_sync() {
        let mut fake = split_j17();
        let victim = fake.gh.as_ref().unwrap().tdg[0];
        fake.gh_deletes = vec![victim];
        let (_, report) = run(&mut fake, Mode::On, false);
        let (_, gh) = targets(&report);
        assert_eq!(gh.written.len(), 1);
        assert_eq!(
            gh.error,
            Some(SyncError::Deleted(vec![(Sheet::watchtower(17), victim)]))
        );
        assert_eq!(fake.calls, ["read_gh", "write_gh"]);
        assert!(report.to_string().contains(
            "\n⚠️ Gest'Hordes : synchro arrêtée, Gest'Hordes a supprimé des relevés contredits \
             par l'écriture, à vérifier : 42 % (tour de guet J17) 3712 - 4507"
        ));
    }

    #[test]
    fn test_failed_write_is_not_retried() {
        let mut fake = split_j17();
        fake.failing = vec!["write_gh"];
        let (_, report) = run(&mut fake, Mode::On, false);
        let (_, gh) = targets(&report);
        assert!(gh.written.is_empty());
        assert_eq!(
            gh.error,
            Some(SyncError::Call("write_gh injoignable".into()))
        );
        assert_eq!(fake.calls, ["read_gh", "write_gh"]);
    }

    /// The MHO write fails but went through: reading again shows what landed.
    #[test]
    fn test_failed_mho_write_is_checked_by_reading_again() {
        let mut fake = split_j17();
        fake.failing = vec!["post_mho"];
        fake.post_lands_anyway = true;
        let (rec, report) = run(&mut fake, Mode::On, true);
        let (mho, _) = targets(&report);
        let first_day: Vec<_> = rec
            .sync
            .to_mho
            .iter()
            .filter(|(s, _)| s.day == 16)
            .copied()
            .collect();
        assert_eq!(mho.written, first_day);
        assert_eq!(
            mho.error,
            Some(SyncError::Call("post_mho injoignable".into()))
        );
        assert_eq!(fake.calls[..3], ["get_mho", "post_mho", "get_mho"]);
    }

    /// Someone else's write landed together with ours and changed a reading MHO held.
    #[test]
    fn test_mho_losing_a_reading_stops_its_sync() {
        let mut fake = split_j17();
        fake.on_post = Some(|payload| {
            payload.planif.insert("_4".into(), None);
        });
        let (_, report) = run(&mut fake, Mode::On, true);
        let (mho, _) = targets(&report);
        let lost = fake_lost_planner();
        assert_eq!(
            mho.error,
            Some(SyncError::Changed(vec![(Sheet::planner(16), lost)]))
        );
        // The first payload was written, the second one never sent.
        assert_eq!(fake.calls.iter().filter(|c| *c == "post_mho").count(), 1);
    }

    /// The J+1 reading at 4 % MHO holds on day 16 in [`split_j17`].
    fn fake_lost_planner() -> Reading {
        parse_text(J17)
            .planner
            .into_iter()
            .find(|r| r.pct == 4)
            .unwrap()
    }

    #[test]
    fn test_gh_moving_to_another_day_stops_its_sync() {
        let mut fake = split_j17();
        let rec = reconcile_fake(&fake);
        fake.gh.as_mut().unwrap().jour = 18;
        let report = run_blocking(sync_with(
            &rec,
            Diagnosis::Solved,
            Mode::On,
            false,
            &mut fake,
        ));
        let (_, gh) = targets(&report);
        assert_eq!(gh.error, Some(SyncError::GhDayChanged(18)));
        assert_eq!(fake.calls, ["read_gh"]);
    }

    #[test]
    fn test_modes() {
        assert_eq!("on".parse(), Ok(Mode::On));
        assert_eq!(" Simulation ".parse(), Ok(Mode::Dry));
        assert_eq!("off".parse(), Ok(Mode::Off));
        assert_eq!(
            "yes".parse::<Mode>(),
            Err("mode de synchro inconnu : yes (off, dry ou on)".into())
        );
        assert_eq!(Mode::default(), Mode::Dry);
    }
}
