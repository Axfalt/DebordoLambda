//! Readings of one attack from `MyHordes` Optimizer (MHO) and Gest'Hordes (GH), compared
//! percentage by percentage: which ones the search can use, which ones look wrong, and which ones
//! each source is missing (the [`SyncPlan`]). Pure logic: fetching and writing are left to the
//! callers.
//!
//! Readings come in [`Sheet`]s, one kind of reading taken on one day. The attack of day `A` uses
//! two of them: its watchtower readings taken on `A` (MHO `estim` of `A`, GH `tdg`) and its J+1
//! readings taken on `A - 1` (MHO `planif` of `A - 1`, GH `planifVeille`, or `planif` when GH's
//! day is `A - 1`). The other sheets both sources hold are compared too, for the sync only.

use crate::engine::{
    AttackMode, DEFAULT_SOUL_MAX, EstimConf, attack_range, day_factor, future_blocks,
    rounds_for_percent,
};
use crate::gh::GhTdg;
use crate::inference::{EstimationError, EstimationInput, Reading};
use crate::mho::MhoEstimations;
use crate::parse::{InputOverrides, fetched_input};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Kind {
    /// Readings of the attack of the day they are taken (MHO `estim`, GH `tdg`).
    Watchtower,
    /// J+1 readings of the next day's attack (MHO `planif`, GH `planif` / `planifVeille`).
    Planner,
}

/// The readings of one kind taken on one day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Sheet {
    /// Day the readings were taken.
    pub day: i64,
    pub kind: Kind,
}

impl Sheet {
    #[must_use]
    pub fn watchtower(day: i64) -> Self {
        Sheet {
            day,
            kind: Kind::Watchtower,
        }
    }

    #[must_use]
    pub fn planner(day: i64) -> Self {
        Sheet {
            day,
            kind: Kind::Planner,
        }
    }

    /// Day of the attack these readings estimate.
    #[must_use]
    pub fn attack_day(self) -> i64 {
        match self.kind {
            Kind::Watchtower => self.day,
            Kind::Planner => self.day + 1,
        }
    }

    /// Rounding block of the displayed bounds.
    #[must_use]
    pub fn blocks(self) -> i64 {
        match self.kind {
            Kind::Watchtower => 1,
            Kind::Planner => future_blocks(self.attack_day()),
        }
    }
}

impl fmt::Display for Sheet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            Kind::Watchtower => write!(f, "tour de guet J{}", self.day),
            Kind::Planner => write!(f, "planificateur J{}", self.day),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Source {
    Mho,
    Gh,
}

impl Source {
    #[must_use]
    pub fn other(self) -> Self {
        match self {
            Source::Mho => Source::Gh,
            Source::Gh => Source::Mho,
        }
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Source::Mho => "MHO",
            Source::Gh => "Gest'Hordes",
        })
    }
}

/// How the two sources compare at one percentage of a sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    /// Same valid reading on both sides.
    Agree,
    /// Only this source holds a valid reading.
    Only(Source),
    /// Two different valid readings. The one breaking nesting with the other percentages is
    /// `likely_wrong`; `None` when both fit or neither does.
    Conflict { likely_wrong: Option<Source> },
    /// No valid reading on either side.
    Rejected,
}

/// One percentage of one sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    pub sheet: Sheet,
    pub pct: u32,
    /// Each source's reading, valid or not.
    pub mho: Option<Reading>,
    pub gh: Option<Reading>,
    pub status: Status,
    /// The reading the search uses: `None` when there is no valid one, when it breaks nesting,
    /// or for a conflict without a likely winner.
    pub used: Option<Reading>,
}

/// Why a reading can't have been displayed by the watchtower.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Invalid {
    /// No number of citizens displays this percentage.
    Percent,
    MinAboveMax,
    /// Outside the bounds of the attack's day, even with the widest offsets and red souls.
    OutOfBounds,
    /// A J+1 bound that isn't a multiple of the day's rounding block.
    NotBlockRounded,
    /// Several different readings at this percentage in one source.
    Duplicate,
}

/// Something wrong in the readings. Each one is left out of the search and of the sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Issue {
    Invalid {
        source: Source,
        sheet: Sheet,
        reading: Reading,
        reason: Invalid,
    },
    /// An entry without both bounds (GH entries can be typed by hand).
    Incomplete {
        source: Source,
        sheet: Sheet,
        pct: u32,
    },
    /// A reading whose bounds don't nest with the other percentages of its sheet: as the
    /// percentage grows, `min` never decreases and `max` never increases.
    BreaksNesting {
        source: Source,
        sheet: Sheet,
        reading: Reading,
    },
    Conflict {
        sheet: Sheet,
        mho: Reading,
        gh: Reading,
        likely_wrong: Option<Source>,
    },
    /// GH's lists are not those of its current day `day` (`aJour: false`): GH is ignored.
    Stale { day: i64 },
}

impl Issue {
    fn sort_key(&self) -> (Option<Sheet>, u32, Option<Source>) {
        match *self {
            Issue::Invalid {
                source,
                sheet,
                reading,
                ..
            }
            | Issue::BreaksNesting {
                source,
                sheet,
                reading,
            } => (Some(sheet), reading.pct, Some(source)),
            Issue::Incomplete { source, sheet, pct } => (Some(sheet), pct, Some(source)),
            Issue::Conflict { sheet, mho, .. } => (Some(sheet), mho.pct, None),
            Issue::Stale { .. } => (None, 0, None),
        }
    }

    /// Whether it casts doubt on what `source` holds in `sheet`.
    fn blames(&self, source: Source, sheet: Sheet) -> bool {
        match *self {
            Issue::Invalid {
                source: s,
                sheet: h,
                ..
            }
            | Issue::Incomplete {
                source: s,
                sheet: h,
                ..
            }
            | Issue::BreaksNesting {
                source: s,
                sheet: h,
                ..
            } => (s, h) == (source, sheet),
            Issue::Conflict {
                sheet: h,
                likely_wrong,
                ..
            } => h == sheet && likely_wrong.is_none_or(|s| s == source),
            Issue::Stale { .. } => false,
        }
    }
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Issue::Invalid {
                source,
                sheet,
                reading: r,
                reason,
            } => {
                write!(f, "{} % ({sheet}) : {source} {} - {}", r.pct, r.min, r.max)?;
                match reason {
                    Invalid::Percent => f.write_str(", valeur et pourcentages incompatibles"),
                    Invalid::MinAboveMax => f.write_str(", min > max"),
                    Invalid::OutOfBounds => {
                        write!(f, ", hors des bornes du J{}", sheet.attack_day())
                    }
                    Invalid::NotBlockRounded => {
                        write!(f, ", pas un multiple de {}", sheet.blocks())
                    }
                    Invalid::Duplicate => f.write_str(", plusieurs relevés différents"),
                }
            }
            Issue::Incomplete { source, sheet, pct } => {
                write!(f, "{pct} % ({sheet}) : {source}, relevé incomplet")
            }
            Issue::BreaksNesting {
                source,
                sheet,
                reading: r,
            } => write!(
                f,
                "{} % ({sheet}) : {source} {} - {}, incohérent avec les autres pourcentages",
                r.pct, r.min, r.max
            ),
            Issue::Conflict {
                sheet,
                mho,
                gh,
                likely_wrong,
            } => {
                write!(
                    f,
                    "{} % ({sheet}) : MHO {} - {} ≠ GH {} - {}",
                    mho.pct, mho.min, mho.max, gh.min, gh.max
                )?;
                match likely_wrong {
                    Some(source) => {
                        write!(f, " — {source} incohérent avec les autres pourcentages")
                    }
                    None => f.write_str(" — impossible de trancher, pourcentage ignoré"),
                }
            }
            Issue::Stale { day } => write!(
                f,
                "Gest'Hordes n'est pas à jour (J{day}) : ses relevés sont ignorés"
            ),
        }
    }
}

/// Valid readings one source is missing, to be written to it. A percentage the target holds,
/// even with an invalid reading, is never part of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncPlan {
    pub to_mho: Vec<(Sheet, Reading)>,
    /// Only GH's current day: its watchtower (`tdg`) and J+1 (`planif`) sheets.
    pub to_gh: Vec<(Sheet, Reading)>,
}

impl SyncPlan {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.to_mho.is_empty() && self.to_gh.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reconciled {
    pub attack_day: i64,
    /// Sorted by sheet, then percentage.
    pub lines: Vec<Line>,
    pub issues: Vec<Issue>,
    pub sync: SyncPlan,
}

impl Reconciled {
    /// Readings of `sheet` the search uses, sorted by percentage.
    #[must_use]
    pub fn used(&self, sheet: Sheet) -> Vec<Reading> {
        self.lines
            .iter()
            .filter(|l| l.sheet == sheet)
            .filter_map(|l| l.used)
            .collect()
    }

    /// Search input of the attack (see [`fetched_input`]).
    ///
    /// # Errors
    ///
    /// [`EstimationError::NoReadings`] when no usable reading of this attack is left.
    pub fn input(&self, overrides: &InputOverrides) -> Result<EstimationInput, EstimationError> {
        fetched_input(
            self.attack_day,
            self.used(Sheet::watchtower(self.attack_day)),
            self.used(Sheet::planner(self.attack_day - 1)),
            overrides,
        )
    }

    /// The comparison, one line per percentage:
    ///
    /// ```text
    /// Relevés           %    MHO          GH           Statut
    /// tour de guet J17  42   3712 - 4507  —            MHO seul → GH
    /// tour de guet J17  46   3712 - 4494  3700 - 4494  ✗ conflit, GH incohérent
    /// ```
    #[must_use]
    pub fn table(&self) -> String {
        self.render(None)
    }

    /// The sheets of [`lines`](Self::lines), in order.
    #[must_use]
    pub fn sheets(&self) -> Vec<Sheet> {
        let mut sheets: Vec<Sheet> = self.lines.iter().map(|l| l.sheet).collect();
        sheets.dedup();
        sheets
    }

    /// [`table`](Self::table) of one sheet, without the sheet column.
    #[must_use]
    pub fn sheet_table(&self, sheet: Sheet) -> String {
        self.render(Some(sheet))
    }

    /// Readings per source: `(used, MHO's, GH's, agreed)`, counted once per sheet and percentage.
    #[must_use]
    pub fn counts(&self) -> (usize, usize, usize, usize) {
        let count = |keep: fn(&Line) -> bool| self.lines.iter().filter(|l| keep(l)).count();
        (
            count(|l| l.used.is_some()),
            count(|l| l.mho.is_some()),
            count(|l| l.gh.is_some()),
            count(|l| l.status == Status::Agree),
        )
    }

    fn render(&self, sheet: Option<Sheet>) -> String {
        let short = |source: Source| match source {
            Source::Mho => "MHO",
            Source::Gh => "GH",
        };
        let value = |r: Option<Reading>| {
            r.map_or_else(|| "—".to_string(), |r| format!("{} - {}", r.min, r.max))
        };
        let planned = |line: &Line, to: Source| {
            let list = match to {
                Source::Mho => &self.sync.to_mho,
                Source::Gh => &self.sync.to_gh,
            };
            line.used.is_some_and(|r| list.contains(&(line.sheet, r)))
        };
        let status = |line: &Line| -> String {
            let left_out = if line.used.is_none() {
                ", écarté"
            } else {
                ""
            };
            match line.status {
                Status::Agree => format!("✓{left_out}"),
                Status::Only(source) => {
                    let to = if planned(line, source.other()) {
                        format!(" → {}", short(source.other()))
                    } else {
                        String::new()
                    };
                    format!("{} seul{left_out}{to}", short(source))
                }
                Status::Conflict {
                    likely_wrong: Some(source),
                } => format!("✗ conflit, {} incohérent", short(source)),
                Status::Conflict { likely_wrong: None } => "✗ conflit, écarté".to_string(),
                Status::Rejected => "✗ invalide".to_string(),
            }
        };
        let header = ["Relevés", "%", "MHO", "GH", "Statut"].map(String::from);
        let rows: Vec<Vec<String>> = std::iter::once(header.to_vec())
            .chain(
                self.lines
                    .iter()
                    .filter(|l| sheet.is_none_or(|s| l.sheet == s))
                    .map(|l| {
                        vec![
                            l.sheet.to_string(),
                            l.pct.to_string(),
                            value(l.mho),
                            value(l.gh),
                            status(l),
                        ]
                    }),
            )
            // Within one sheet, the sheet column says nothing.
            .map(|row| row.into_iter().skip(usize::from(sheet.is_some())).collect())
            .collect();
        let columns = rows[0].len();
        let mut widths = vec![0; columns - 1];
        for row in &rows {
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = (*width).max(cell.chars().count());
            }
        }
        let mut out = String::new();
        for row in &rows {
            for (cell, &width) in row.iter().zip(&widths) {
                out.push_str(cell);
                out.push_str(&" ".repeat(width - cell.chars().count() + 2));
            }
            out.push_str(&row[columns - 1]);
            out.push('\n');
        }
        out
    }

    fn valid(&self, sheet: Sheet, source: Source) -> Vec<Reading> {
        self.lines
            .iter()
            .filter(|l| l.sheet == sheet)
            .filter_map(|l| l.valid(source))
            .collect()
    }

    /// Search input of the attack from `source`'s valid readings alone, kept even when they break
    /// nesting, for the [`Diagnosis`].
    ///
    /// # Errors
    ///
    /// [`EstimationError::NoReadings`] when `source` holds no valid reading of this attack.
    pub fn source_input(
        &self,
        source: Source,
        overrides: &InputOverrides,
    ) -> Result<EstimationInput, EstimationError> {
        fetched_input(
            self.attack_day,
            self.valid(Sheet::watchtower(self.attack_day), source),
            self.valid(Sheet::planner(self.attack_day - 1), source),
            overrides,
        )
    }

    /// How the diagnosis checks `source`'s readings alone once [`input`](Self::input) finds no
    /// seed: searched only when they differ from the reconciled ones and could pin the seed.
    #[must_use]
    pub fn source_check(&self, source: Source, overrides: &InputOverrides) -> SourceCheck {
        let Ok(own) = self.source_input(source, overrides) else {
            return SourceCheck::TooFew;
        };
        if self.input(overrides).as_ref() == Ok(&own) {
            return SourceCheck::SameAsReconciled;
        }
        let pcts: BTreeSet<u32> = own
            .readings
            .iter()
            .chain(&own.planner)
            .map(|r| r.pct)
            .collect();
        if pcts.len() < MIN_SOLVING_READINGS {
            SourceCheck::TooFew
        } else {
            SourceCheck::Search(own)
        }
    }

    /// [`Diagnosis`] of the readings once the search on [`input`](Self::input) left `runs`
    /// compatible runs ([`Estimate::seed_count`](crate::Estimate::seed_count), 0 when it found
    /// none). Only then does it search a source's readings alone (see
    /// [`source_check`](Self::source_check)), `search` giving the runs an input leaves: at most
    /// 2 extra searches.
    pub fn diagnose(
        &self,
        overrides: &InputOverrides,
        runs: u64,
        mut search: impl FnMut(&EstimationInput) -> u64,
    ) -> Diagnosis {
        if runs > 0 {
            return Diagnosis::new(runs, None, None);
        }
        let mut finds = |input: &EstimationInput| search(input) > 0;
        let mho = self
            .source_check(Source::Mho, overrides)
            .outcome(&mut finds);
        let gh = self.source_check(Source::Gh, overrides).outcome(&mut finds);
        Diagnosis::new(0, mho, gh)
    }
}

/// Distinct percentages a source's readings need for its search alone to pin the seed: with
/// fewer, it finds seeds whatever their values, so it proves nothing.
pub const MIN_SOLVING_READINGS: usize = 8;

/// What the diagnosis does with one source's readings once the reconciled ones find no seed.
#[derive(Debug, Clone, PartialEq)]
pub enum SourceCheck {
    /// They are the reconciled readings: they find no seed either, without searching again.
    SameAsReconciled,
    /// Fewer than [`MIN_SOLVING_READINGS`] distinct percentages: not searched, the outcome stays
    /// unknown.
    TooFew,
    /// A search to run on them alone.
    Search(EstimationInput),
}

impl SourceCheck {
    /// Whether these readings alone find a seed, `None` when unknown. `search` only runs for
    /// [`SourceCheck::Search`].
    pub fn outcome(&self, search: impl FnOnce(&EstimationInput) -> bool) -> Option<bool> {
        match self {
            SourceCheck::SameAsReconciled => Some(false),
            SourceCheck::TooFew => None,
            SourceCheck::Search(input) => Some(search(input)),
        }
    }
}

impl Line {
    /// `source`'s reading at this percentage when it passed the checks on its own (it may still
    /// break nesting).
    #[must_use]
    pub fn valid(&self, source: Source) -> Option<Reading> {
        let reading = match source {
            Source::Mho => self.mho,
            Source::Gh => self.gh,
        };
        match self.status {
            Status::Agree | Status::Conflict { .. } => reading,
            Status::Only(only) if only == source => reading,
            Status::Only(_) | Status::Rejected => None,
        }
    }
}

/// What the seed searches say about the readings. The sync only spreads readings once they
/// solve the seed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Diagnosis {
    /// The reconciled readings leave one compatible run: the seed is solved.
    Solved,
    /// The reconciled readings are consistent but leave several runs: no sync until the seed is
    /// solved.
    Consistent { runs: u64 },
    /// The other source's readings alone find seeds, but not with this source's: it holds a wrong
    /// reading.
    Wrong(Source),
    /// Each source's readings alone find seeds, but not together: one of them holds a wrong
    /// reading.
    Disagree,
    /// No seed replays the readings, and no source's readings alone could be shown to: a wrong
    /// reading, or wrong settings (day, red souls).
    Inconsistent,
}

impl Diagnosis {
    /// `reconciled`: compatible runs [`Reconciled::input`] leaves ([`Summary::seeds`](crate::Summary),
    /// 0 when it finds none). `mho` / `gh`: whether that source's readings alone find a seed
    /// ([`SourceCheck::outcome`]), `None` when they weren't searched.
    #[must_use]
    pub fn new(reconciled: u64, mho: Option<bool>, gh: Option<bool>) -> Self {
        match (reconciled, mho, gh) {
            (1, _, _) => Diagnosis::Solved,
            (runs @ 2.., _, _) => Diagnosis::Consistent { runs },
            (0, Some(true), Some(true)) => Diagnosis::Disagree,
            (0, Some(true), _) => Diagnosis::Wrong(Source::Gh),
            (0, _, Some(true)) => Diagnosis::Wrong(Source::Mho),
            (0, _, _) => Diagnosis::Inconsistent,
        }
    }

    /// The sync only writes readings that solve the seed.
    #[must_use]
    pub fn allows_sync(self) -> bool {
        self == Diagnosis::Solved
    }
}

impl fmt::Display for Diagnosis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Diagnosis::Solved => f.write_str("seed trouvée"),
            Diagnosis::Consistent { runs } => write!(
                f,
                "{runs} runs compatibles, seed pas encore trouvée : pas de synchro."
            ),
            Diagnosis::Wrong(source) => write!(
                f,
                "{source} contient un relevé faux : les relevés {} seuls donnent des seeds, pas \
                 avec les siens. Synchro annulée.",
                source.other()
            ),
            Diagnosis::Disagree => f.write_str(
                "MHO et Gest'Hordes donnent chacun des seeds, mais aucune avec leurs relevés \
                 réunis : l'un des deux contient un relevé faux. Synchro annulée.",
            ),
            Diagnosis::Inconsistent => f.write_str(
                "aucune seed ne reproduit ces relevés : vérifiez les relevés, le jour et les âmes \
                 rouges. Synchro annulée.",
            ),
        }
    }
}

/// Entries of one sheet in one source: percentage and reading (`None` when incomplete).
type Entries = Vec<(u32, Option<Reading>)>;

/// What one source holds of one sheet.
#[derive(Default)]
struct Side {
    /// Every percentage holding an entry, even an unusable one: never written over.
    present: BTreeSet<u32>,
    /// First complete reading per percentage, as shown in the lines.
    shown: BTreeMap<u32, Reading>,
    valid: BTreeMap<u32, Reading>,
}

/// Widest displayed bounds of an attack: the generator keeps the hidden targets within the day's
/// range, initial offsets stay below `factor * (variance + shift)` percent, and red souls only
/// raise the bounds, up to `soul_max`.
fn bounds(attack_day: i64, blocks: i64, soul_max: f64) -> (i64, i64) {
    let conf = EstimConf::default();
    let day = attack_day.max(1);
    let (lo, hi) = attack_range(day, AttackMode::Normal);
    let margin = day_factor(day) * (conf.variance + conf.shift) as f64 / 100.0;
    (
        (lo as f64 * (1.0 - margin)).floor() as i64 - blocks,
        (hi as f64 * (1.0 + margin) * soul_max).ceil() as i64 + blocks,
    )
}

fn check(sheet: Sheet, r: Reading, soul_max: f64) -> Option<Invalid> {
    let blocks = sheet.blocks();
    let (lo, hi) = bounds(sheet.attack_day(), blocks, soul_max);
    if rounds_for_percent(r.pct).is_none() {
        Some(Invalid::Percent)
    } else if r.min > r.max {
        Some(Invalid::MinAboveMax)
    } else if r.min < lo || r.max > hi {
        Some(Invalid::OutOfBounds)
    } else if r.min.rem_euclid(blocks) != 0 || r.max.rem_euclid(blocks) != 0 {
        Some(Invalid::NotBlockRounded)
    } else {
        None
    }
}

fn side(
    source: Source,
    sheet: Sheet,
    entries: &Entries,
    soul_max: f64,
    issues: &mut Vec<Issue>,
) -> Side {
    let mut side = Side::default();
    let mut by_pct: BTreeMap<u32, Vec<Reading>> = BTreeMap::new();
    for &(pct, reading) in entries {
        side.present.insert(pct);
        match reading {
            None => issues.push(Issue::Incomplete { source, sheet, pct }),
            Some(r) => {
                let same_pct = by_pct.entry(pct).or_default();
                if !same_pct.contains(&r) {
                    same_pct.push(r);
                }
            }
        }
    }
    for (pct, readings) in by_pct {
        side.shown.insert(pct, readings[0]);
        let reason = if readings.len() > 1 {
            Some(Invalid::Duplicate)
        } else {
            check(sheet, readings[0], soul_max)
        };
        match reason {
            None => {
                side.valid.insert(pct, readings[0]);
            }
            Some(reason) => issues.extend(readings.into_iter().map(|reading| Issue::Invalid {
                source,
                sheet,
                reading,
                reason,
            })),
        }
    }
    side
}

/// Whether two readings of one sheet can share an offset path: the higher percentage's bounds lie
/// within the lower one's.
pub(crate) fn nested(a: &Reading, b: &Reading) -> bool {
    let (lo, hi) = if a.pct <= b.pct { (a, b) } else { (b, a) };
    lo.min <= hi.min && lo.max >= hi.max
}

fn breaks(r: &Reading, others: &[Reading]) -> bool {
    others.iter().any(|o| o.pct != r.pct && !nested(r, o))
}

fn used_where(lines: &[Line], keep: impl Fn(&Line) -> bool) -> Vec<Reading> {
    lines
        .iter()
        .filter(|l| keep(l))
        .filter_map(|l| l.used)
        .collect()
}

/// Leaves out the readings of the `which` lines that break nesting with `others`.
fn drop_breaking(
    lines: &mut [Line],
    which: impl Fn(&Line) -> bool,
    others: &[Reading],
    issues: &mut Vec<Issue>,
) {
    for line in lines.iter_mut().filter(|l| which(l)) {
        let Some(reading) = line.used else {
            continue;
        };
        if !breaks(&reading, others) {
            continue;
        }
        line.used = None;
        let sources = match line.status {
            Status::Only(source) => vec![source],
            _ => vec![Source::Mho, Source::Gh],
        };
        for source in sources {
            issues.push(Issue::BreaksNesting {
                source,
                sheet: line.sheet,
                reading,
            });
        }
    }
}

/// Leaves out the readings of `lines` (one sheet) that break nesting, then settles its conflicts.
/// A reading both sources agree on is trusted first, so single-source readings are checked
/// against them before being checked against each other.
fn settle(lines: &mut [Line], issues: &mut Vec<Issue>) {
    let agreed = |l: &Line| l.status == Status::Agree;
    let single = |l: &Line| matches!(l.status, Status::Only(_));
    let conflict = |l: &Line| matches!(l.status, Status::Conflict { .. });

    let others = used_where(lines, agreed);
    drop_breaking(lines, agreed, &others, issues);
    let others = used_where(lines, agreed);
    drop_breaking(lines, single, &others, issues);
    let others = used_where(lines, single);
    drop_breaking(lines, single, &others, issues);

    // A conflict is settled when exactly one side fits the readings left.
    let base = used_where(lines, |_| true);
    for line in lines.iter_mut().filter(|l| conflict(l)) {
        let (Some(mho), Some(gh)) = (line.mho, line.gh) else {
            continue;
        };
        let (used, likely_wrong) = match (breaks(&mho, &base), breaks(&gh, &base)) {
            (false, true) => (Some(mho), Some(Source::Gh)),
            (true, false) => (Some(gh), Some(Source::Mho)),
            _ => (None, None),
        };
        line.used = used;
        line.status = Status::Conflict { likely_wrong };
    }
    // Winners chosen one by one may still not nest with each other.
    let winners = used_where(lines, conflict);
    for line in lines.iter_mut().filter(|l| conflict(l)) {
        if line.used.is_some_and(|r| breaks(&r, &winners)) {
            line.used = None;
            line.status = Status::Conflict { likely_wrong: None };
        }
    }
    for line in lines.iter() {
        if let (Status::Conflict { likely_wrong }, Some(mho), Some(gh)) =
            (line.status, line.mho, line.gh)
        {
            issues.push(Issue::Conflict {
                sheet: line.sheet,
                mho,
                gh,
                likely_wrong,
            });
        }
    }
}

fn line(sheet: Sheet, pct: u32, mho: &Side, gh: &Side) -> Line {
    let (status, used) = match (mho.valid.get(&pct), gh.valid.get(&pct)) {
        (Some(&a), Some(&b)) if a == b => (Status::Agree, Some(a)),
        (Some(_), Some(_)) => (Status::Conflict { likely_wrong: None }, None),
        (Some(&a), None) => (Status::Only(Source::Mho), Some(a)),
        (None, Some(&b)) => (Status::Only(Source::Gh), Some(b)),
        (None, None) => (Status::Rejected, None),
    };
    Line {
        sheet,
        pct,
        mho: mho.shown.get(&pct).copied(),
        gh: gh.shown.get(&pct).copied(),
        status,
        used,
    }
}

/// Compares the readings of the attack of `attack_day` held by MHO (the payloads of that day,
/// `attack`, and of the day before, `eve`) and by GH. Any of them may be missing. `overrides`
/// gives the red-soul cap the bounds check allows.
#[must_use]
pub fn reconcile(
    attack_day: i64,
    attack: Option<&MhoEstimations>,
    eve: Option<&MhoEstimations>,
    gh: Option<&GhTdg>,
    overrides: &InputOverrides,
) -> Reconciled {
    let soul_max = overrides.soul_max.unwrap_or(DEFAULT_SOUL_MAX);
    let mut issues = Vec::new();

    // Every sheet each source knows, even empty.
    let mut known: BTreeMap<(Sheet, Source), Entries> = BTreeMap::new();
    let complete = |readings: Vec<Reading>| -> Entries {
        readings.into_iter().map(|r| (r.pct, Some(r))).collect()
    };
    for (day, payload) in [(attack_day, attack), (attack_day - 1, eve)] {
        if let Some(p) = payload {
            known.insert((Sheet::watchtower(day), Source::Mho), complete(p.today()));
            known.insert((Sheet::planner(day), Source::Mho), complete(p.planner()));
        }
    }
    let gh_day = match gh {
        Some(g) if g.a_jour => {
            let entries = |lines: &[crate::gh::GhLine]| -> Entries {
                lines
                    .iter()
                    .map(|l| (l.val_pourcentage, l.reading()))
                    .collect()
            };
            known.insert((Sheet::watchtower(g.jour), Source::Gh), entries(&g.tdg));
            known.insert((Sheet::planner(g.jour), Source::Gh), entries(&g.planif));
            known.insert(
                (Sheet::planner(g.jour - 1), Source::Gh),
                entries(&g.planif_veille),
            );
            Some(g.jour)
        }
        Some(g) => {
            issues.push(Issue::Stale { day: g.jour });
            None
        }
        None => None,
    };

    // The attack's sheets, and the other sheets both sources know.
    let relevant = [
        Sheet::watchtower(attack_day),
        Sheet::planner(attack_day - 1),
    ];
    let knows = |sheet: Sheet, source: Source| known.contains_key(&(sheet, source));
    let sheets: BTreeSet<Sheet> = known
        .keys()
        .map(|&(sheet, _)| sheet)
        .filter(|&s| relevant.contains(&s) || (knows(s, Source::Mho) && knows(s, Source::Gh)))
        .collect();

    let mut sides: BTreeMap<(Sheet, Source), Side> = BTreeMap::new();
    for (&(sheet, source), entries) in &known {
        if sheets.contains(&sheet) {
            let side = side(source, sheet, entries, soul_max, &mut issues);
            sides.insert((sheet, source), side);
        }
    }

    let mut lines = Vec::new();
    let empty = Side::default();
    for &sheet in &sheets {
        let mho = sides.get(&(sheet, Source::Mho)).unwrap_or(&empty);
        let gh = sides.get(&(sheet, Source::Gh)).unwrap_or(&empty);
        let mut sheet_lines: Vec<Line> = mho
            .present
            .union(&gh.present)
            .map(|&pct| line(sheet, pct, mho, gh))
            .collect();
        settle(&mut sheet_lines, &mut issues);
        lines.extend(sheet_lines);
    }

    // A reading goes to the other source when it lacks that percentage, can write the sheet, and
    // nothing casts doubt on what the giving source holds in it.
    let doubtful = |source: Source, sheet: Sheet| issues.iter().any(|i| i.blames(source, sheet));
    let mut sync = SyncPlan::default();
    for line in &lines {
        let (Some(reading), Status::Only(from)) = (line.used, line.status) else {
            continue;
        };
        let to = from.other();
        let Some(target) = sides.get(&(line.sheet, to)) else {
            continue;
        };
        let writable = to == Source::Mho || gh_day == Some(line.sheet.day);
        if writable && !target.present.contains(&line.pct) && !doubtful(from, line.sheet) {
            match to {
                Source::Mho => sync.to_mho.push((line.sheet, reading)),
                Source::Gh => sync.to_gh.push((line.sheet, reading)),
            }
        }
    }

    issues.sort_by_key(Issue::sort_key);
    Reconciled {
        attack_day,
        lines,
        issues,
        sync,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::GhLine;
    use crate::mho::MhoValue;
    use crate::parse::{ParsedText, parse_text};
    use rand::RngExt;
    use rand_mt::Mt64;

    const J14: &str = include_str!("../tests/data/j14_real_attack_2362.txt");
    const J17: &str = include_str!("../tests/data/j17_real_attack_4115_red_soul.txt");

    fn r(pct: u32, min: i64, max: i64) -> Reading {
        Reading { pct, min, max }
    }

    fn mho(day: i64, estim: &[Reading], planif: &[Reading]) -> MhoEstimations {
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

    fn gh_lines(readings: &[Reading]) -> Vec<GhLine> {
        readings.iter().copied().map(GhLine::from).collect()
    }

    fn gh(jour: i64, tdg: &[Reading], planif: &[Reading], veille: &[Reading]) -> GhTdg {
        GhTdg {
            jour,
            a_jour: true,
            hard: false,
            tdg: gh_lines(tdg),
            planif: gh_lines(planif),
            planif_veille: gh_lines(veille),
        }
    }

    fn no_overrides() -> InputOverrides {
        InputOverrides::default()
    }

    /// Today's watchtower readings of J17, valid and nested (from the real day).
    fn j17_today(pcts: &[u32]) -> Vec<Reading> {
        parse_text(J17)
            .readings
            .into_iter()
            .filter(|r| pcts.contains(&r.pct))
            .collect()
    }

    /// Each reading goes to the first source, the second one, or both.
    fn split(readings: &[Reading], rng: &mut Mt64) -> (Vec<Reading>, Vec<Reading>) {
        let (mut a, mut b) = (Vec::new(), Vec::new());
        for &reading in readings {
            match rng.random_range(0..3) {
                0 => a.push(reading),
                1 => b.push(reading),
                _ => {
                    a.push(reading);
                    b.push(reading);
                }
            }
        }
        (a, b)
    }

    fn missing_from(all: &[Reading], present: &[Reading]) -> Vec<Reading> {
        all.iter()
            .filter(|r| !present.contains(r))
            .copied()
            .collect()
    }

    fn with_sheet(sheet: Sheet, readings: Vec<Reading>) -> Vec<(Sheet, Reading)> {
        readings.into_iter().map(|r| (sheet, r)).collect()
    }

    /// Readings written to `sheet` by a sync.
    fn written(sync: &[(Sheet, Reading)], sheet: Sheet) -> Vec<Reading> {
        sync.iter()
            .filter(|(s, _)| *s == sheet)
            .map(|&(_, r)| r)
            .collect()
    }

    /// A real day split between MHO and GH, with overlaps, reconciles to the original readings,
    /// and the sync gives each source what it lacks; syncing then leaves nothing to sync.
    #[test]
    fn test_split_day_reconciles_to_the_original_readings() {
        for (text, day) in [(J14, 14), (J17, 17)] {
            let parsed: ParsedText = parse_text(text);
            let (today, eve) = (Sheet::watchtower(day), Sheet::planner(day - 1));
            let mut rng = Mt64::new(day as u64);
            for _ in 0..50 {
                let (mho_today, gh_today) = split(&parsed.readings, &mut rng);
                let (mho_eve, gh_eve) = split(&parsed.planner, &mut rng);
                let attack = mho(day, &mho_today, &[]);
                let eve_payload = mho(day - 1, &[], &mho_eve);
                let gh_state = gh(day, &gh_today, &[], &gh_eve);
                let o = no_overrides();
                let rec = reconcile(day, Some(&attack), Some(&eve_payload), Some(&gh_state), &o);

                assert_eq!(rec.issues, Vec::new());
                let input = rec.input(&o).unwrap();
                assert_eq!(input.readings, parsed.readings);
                assert_eq!(input.planner, parsed.planner);
                // Sheets come by day: the eve's planner first.
                let mut to_mho = with_sheet(eve, missing_from(&parsed.planner, &mho_eve));
                to_mho.extend(with_sheet(
                    today,
                    missing_from(&parsed.readings, &mho_today),
                ));
                assert_eq!(rec.sync.to_mho, to_mho);
                // GH can't write its eve planner.
                let to_gh = with_sheet(today, missing_from(&parsed.readings, &gh_today));
                assert_eq!(rec.sync.to_gh, to_gh);

                let attack = attack
                    .with_added(&written(&rec.sync.to_mho, today), &[])
                    .unwrap();
                let eve_payload = eve_payload
                    .with_added(&[], &written(&rec.sync.to_mho, eve))
                    .unwrap();
                let mut gh_state = gh_state;
                gh_state
                    .tdg
                    .extend(gh_lines(&written(&rec.sync.to_gh, today)));
                let again = reconcile(day, Some(&attack), Some(&eve_payload), Some(&gh_state), &o);
                assert!(again.sync.is_empty(), "{:?}", again.sync);
                assert_eq!(again.input(&o).unwrap(), input);
            }
        }
    }

    fn j17_overrides() -> InputOverrides {
        InputOverrides {
            red_souls: Some(1),
            ..no_overrides()
        }
    }

    /// The real J17 day split between MHO (even watchtower readings, odd planner ones) and GH
    /// (the rest), after `edit` changes either side's watchtower readings.
    fn split_j17(edit: impl FnOnce(&mut Vec<Reading>, &mut Vec<Reading>)) -> Reconciled {
        let parsed = parse_text(J17);
        let half = |readings: &[Reading], parity: usize| -> Vec<Reading> {
            readings
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 2 == parity)
                .map(|(_, &r)| r)
                .collect()
        };
        let (mut mho_today, mut gh_today) = (half(&parsed.readings, 0), half(&parsed.readings, 1));
        edit(&mut mho_today, &mut gh_today);
        let attack = mho(17, &mho_today, &[]);
        let eve = mho(16, &[], &half(&parsed.planner, 1));
        let gh_state = gh(17, &gh_today, &[], &half(&parsed.planner, 0));
        reconcile(
            17,
            Some(&attack),
            Some(&eve),
            Some(&gh_state),
            &j17_overrides(),
        )
    }

    /// Compatible runs `input` leaves among the J17 day's seed, `0x9e76c676` (the only one
    /// searched).
    fn j17_runs(input: &EstimationInput) -> u64 {
        let progress = std::sync::atomic::AtomicU64::new(0);
        let conf = EstimConf::default();
        crate::estimate(input, &conf, 0x9e76_c676..=0x9e76_c676, &progress)
            .map_or(0, |estimate| estimate.seed_count())
    }

    /// Adds `delta` to the max of the reading at `pct`.
    fn shift_max(readings: &mut [Reading], pct: u32, delta: i64) {
        readings.iter_mut().find(|r| r.pct == pct).unwrap().max += delta;
    }

    /// The J17 day split between MHO and GH still pins seed `0x9e76c676`.
    #[test]
    fn test_split_real_day_17_pins_the_same_seed() {
        let rec = split_j17(|_, _| {});
        let est = crate::estimate(
            &rec.input(&j17_overrides()).unwrap(),
            &EstimConf::default(),
            0x9e76_c676..=0x9e76_c676,
            &std::sync::atomic::AtomicU64::new(0),
        )
        .unwrap();
        assert_eq!(est.seed_count(), 1);
        assert_eq!(est.attack(), (3949, 3971));
    }

    #[test]
    fn test_solved_seed_needs_no_other_search() {
        let rec = split_j17(|_, _| {});
        let mut searches = 0;
        let o = j17_overrides();
        let diagnosis = rec.diagnose(&o, j17_runs(&rec.input(&o).unwrap()), |input| {
            searches += 1;
            j17_runs(input)
        });
        assert_eq!((diagnosis, searches), (Diagnosis::Solved, 0));
        assert!(diagnosis.allows_sync());
    }

    /// A wrong GH reading that passes every check of its own (50 %: 4473 instead of 4472, still
    /// nested between MHO's 46 % and 54 %) breaks the search, and only GH's readings do.
    #[test]
    fn test_diagnosis_finds_the_source_with_a_wrong_reading() {
        let rec = split_j17(|_, gh_today| shift_max(gh_today, 50, 1));
        assert_eq!(rec.issues, Vec::new());
        assert!(!rec.sync.is_empty());

        let o = j17_overrides();
        let mut searches = 0;
        let diagnosis = rec.diagnose(&o, j17_runs(&rec.input(&o).unwrap()), |input| {
            searches += 1;
            j17_runs(input)
        });
        assert_eq!((diagnosis, searches), (Diagnosis::Wrong(Source::Gh), 2));
        assert!(!diagnosis.allows_sync());
        assert_eq!(
            diagnosis.to_string(),
            "Gest'Hordes contient un relevé faux : les relevés MHO seuls donnent des seeds, pas \
             avec les siens. Synchro annulée."
        );
    }

    /// GH holds 7 readings, one of them wrong: too few to pin the seed alone, so only MHO's
    /// readings are searched again, and they clear MHO.
    #[test]
    fn test_source_with_too_few_readings_is_not_searched() {
        let parsed = parse_text(J17);
        let gh_pcts = [50, 58, 67, 75, 83, 92, 100];
        let (mut gh_today, mho_today): (Vec<Reading>, Vec<Reading>) = parsed
            .readings
            .iter()
            .partition(|r| gh_pcts.contains(&r.pct));
        // Still nested between MHO's 46 % (max 4494) and 54 % (max 4449).
        shift_max(&mut gh_today, 50, 1);
        let attack = mho(17, &mho_today, &[]);
        let eve = mho(16, &[], &parsed.planner);
        let gh_state = gh(17, &gh_today, &[], &[]);
        let o = j17_overrides();
        let rec = reconcile(17, Some(&attack), Some(&eve), Some(&gh_state), &o);
        assert_eq!(rec.issues, Vec::new());
        assert_eq!(rec.source_check(Source::Gh, &o), SourceCheck::TooFew);
        assert!(matches!(
            rec.source_check(Source::Mho, &o),
            SourceCheck::Search(_)
        ));

        let mut searches = 0;
        let diagnosis = rec.diagnose(&o, j17_runs(&rec.input(&o).unwrap()), |input| {
            searches += 1;
            j17_runs(input)
        });
        assert_eq!((diagnosis, searches), (Diagnosis::Wrong(Source::Gh), 1));
    }

    /// Both sources hold the same readings: their searches alone would be the reconciled one.
    #[test]
    fn test_same_readings_on_both_sides_are_not_searched_again() {
        let parsed = parse_text(J17);
        let mut today = parsed.readings.clone();
        shift_max(&mut today, 50, 1);
        let attack = mho(17, &today, &[]);
        let eve = mho(16, &[], &parsed.planner);
        let gh_state = gh(17, &today, &[], &parsed.planner);
        let o = j17_overrides();
        let rec = reconcile(17, Some(&attack), Some(&eve), Some(&gh_state), &o);
        assert_eq!(
            rec.source_check(Source::Mho, &o),
            SourceCheck::SameAsReconciled
        );
        assert_eq!(
            rec.source_check(Source::Gh, &o),
            SourceCheck::SameAsReconciled
        );

        let mut searches = 0;
        let diagnosis = rec.diagnose(&o, j17_runs(&rec.input(&o).unwrap()), |input| {
            searches += 1;
            j17_runs(input)
        });
        assert_eq!((diagnosis, searches), (Diagnosis::Inconsistent, 0));
    }

    /// 8 distinct percentages are enough to search; a percentage read on both the watchtower and
    /// the eve planner counts once.
    #[test]
    fn test_readings_needed_to_search_a_source_alone() {
        let today = j17_today(&[33, 42, 46, 50, 54, 58, 63, 67]);
        let planner_33 = r(33, 3660, 4560);
        let o = no_overrides();
        let check = |gh_today: &[Reading], veille: &[Reading]| {
            let attack = mho(17, &[r(100, 3869, 4218)], &[]);
            let gh_state = gh(17, gh_today, &[], veille);
            reconcile(17, Some(&attack), None, Some(&gh_state), &o).source_check(Source::Gh, &o)
        };
        assert!(matches!(check(&today, &[]), SourceCheck::Search(_)));
        assert_eq!(check(&today[..7], &[]), SourceCheck::TooFew);
        assert_eq!(check(&today[..7], &[planner_33]), SourceCheck::TooFew);
        assert!(matches!(
            check(&today[..7], &[r(0, 3460, 4640)]),
            SourceCheck::Search(_)
        ));
        let mho_only = reconcile(17, Some(&mho(17, &today, &[])), None, None, &o);
        assert_eq!(mho_only.source_check(Source::Gh, &o), SourceCheck::TooFew);
    }

    #[test]
    fn test_diagnosis_with_wrong_readings_on_both_sides() {
        // MHO's 46 % (4493 instead of 4494) still nests between GH's 42 % and 50 %.
        let rec = split_j17(|mho_today, gh_today| {
            shift_max(mho_today, 46, -1);
            shift_max(gh_today, 50, 1);
        });
        assert_eq!(rec.issues, Vec::new());
        let diagnosis = rec.diagnose(
            &j17_overrides(),
            j17_runs(&rec.input(&j17_overrides()).unwrap()),
            j17_runs,
        );
        assert_eq!(diagnosis, Diagnosis::Inconsistent);
    }

    #[test]
    fn test_source_input_keeps_only_that_sources_valid_readings() {
        let good = j17_today(&[42, 46, 50, 54]);
        // 46 %: an unsettled conflict; 50 %: invalid on MHO; 54 %: GH breaks nesting with 42 %.
        let attack = mho(17, &[good[0], good[1], r(50, 4472, 3740)], &[]);
        let gh_state = gh(
            17,
            &[r(46, 3712, 4490), good[2], r(54, 3700, 4449)],
            &[],
            &[],
        );
        let o = no_overrides();
        let rec = reconcile(17, Some(&attack), None, Some(&gh_state), &o);
        assert_eq!(
            rec.source_input(Source::Mho, &o).unwrap().readings,
            good[..2]
        );
        assert_eq!(
            rec.source_input(Source::Gh, &o).unwrap().readings,
            vec![r(46, 3712, 4490), good[2], r(54, 3700, 4449)]
        );
        let none = reconcile(17, Some(&attack), None, None, &o);
        assert_eq!(
            none.source_input(Source::Gh, &o),
            Err(EstimationError::NoReadings)
        );
    }

    /// Readings that leave several runs are consistent, but nothing is synced until the seed is
    /// solved, and no source is searched alone.
    #[test]
    fn test_unsolved_seed_stops_the_sync() {
        let rec = split_j17(|_, _| {});
        let mut searches = 0;
        let diagnosis = rec.diagnose(&j17_overrides(), 12, |_| {
            searches += 1;
            1
        });
        assert_eq!(
            (diagnosis, searches),
            (Diagnosis::Consistent { runs: 12 }, 0)
        );
        assert!(!diagnosis.allows_sync());
        assert_eq!(
            diagnosis.to_string(),
            "12 runs compatibles, seed pas encore trouvée : pas de synchro."
        );
    }

    #[test]
    fn test_diagnosis_outcomes() {
        use Diagnosis::{Consistent, Disagree, Inconsistent, Solved, Wrong};
        let cases = [
            ((1, None, None), Solved),
            ((2, None, None), Consistent { runs: 2 }),
            ((3, Some(false), Some(false)), Consistent { runs: 3 }),
            ((0, Some(true), Some(true)), Disagree),
            ((0, Some(true), Some(false)), Wrong(Source::Gh)),
            ((0, Some(true), None), Wrong(Source::Gh)),
            ((0, Some(false), Some(true)), Wrong(Source::Mho)),
            ((0, Some(false), Some(false)), Inconsistent),
            ((0, None, Some(false)), Inconsistent),
            ((0, None, None), Inconsistent),
        ];
        for ((reconciled, mho, gh), expected) in cases {
            let diagnosis = Diagnosis::new(reconciled, mho, gh);
            assert_eq!(diagnosis, expected);
            assert_eq!(diagnosis.allows_sync(), reconciled == 1);
        }
    }

    #[test]
    fn test_without_gh_the_input_is_mhos() {
        let parsed = parse_text(J17);
        let attack = mho(17, &parsed.readings, &[r(0, 3900, 5000)]);
        let eve = mho(16, &[r(33, 3000, 3500)], &parsed.planner);
        let o = no_overrides();
        let rec = reconcile(17, Some(&attack), Some(&eve), None, &o);
        assert_eq!(
            rec.input(&o),
            crate::mho::attack_input(17, Some(&attack), Some(&eve), &o)
        );
        // Only the attack's two sheets are compared.
        let sheets: BTreeSet<Sheet> = rec.lines.iter().map(|l| l.sheet).collect();
        assert_eq!(
            sheets,
            BTreeSet::from([Sheet::planner(16), Sheet::watchtower(17)])
        );
        assert!(rec.sync.is_empty());
    }

    /// Estimating tomorrow's attack (J18) on J17: GH's `planif` is the attack's J+1 sheet, and
    /// GH can write it.
    #[test]
    fn test_future_attack_uses_and_syncs_todays_planner() {
        let planner = [r(0, 3900, 5000), r(4, 3900, 4980), r(8, 3920, 4980)];
        let today = mho(17, &j17_today(&[33]), &planner[..2]);
        let gh_state = gh(17, &j17_today(&[33, 42]), &planner[1..], &[]);
        let o = no_overrides();
        let rec = reconcile(18, None, Some(&today), Some(&gh_state), &o);

        let input = rec.input(&o).unwrap();
        assert_eq!((input.day, input.future), (17, true));
        assert_eq!(input.readings, planner);
        assert_eq!(
            rec.sync.to_mho,
            vec![
                (Sheet::watchtower(17), j17_today(&[42])[0]),
                (Sheet::planner(17), planner[2])
            ]
        );
        assert_eq!(rec.sync.to_gh, vec![(Sheet::planner(17), planner[0])]);
    }

    #[test]
    fn test_stale_gh_is_ignored() {
        let mut gh_state = gh(17, &j17_today(&[42]), &[], &[]);
        gh_state.a_jour = false;
        let attack = mho(17, &j17_today(&[33]), &[]);
        let o = no_overrides();
        let rec = reconcile(17, Some(&attack), None, Some(&gh_state), &o);
        assert_eq!(rec.issues, vec![Issue::Stale { day: 17 }]);
        assert_eq!(rec.input(&o).unwrap().readings, j17_today(&[33]));
        assert!(rec.sync.is_empty());
    }

    /// GH holds one bad reading next to good ones: it's reported and left out, and GH's other
    /// readings of that sheet aren't copied to MHO, though the search still uses them.
    fn assert_invalid(bad: Reading, sheet: Sheet, reason: Invalid) {
        let good = j17_today(&[33, 42]);
        let (tdg, veille) = match sheet.kind {
            Kind::Watchtower => (vec![good[1], bad], vec![]),
            Kind::Planner => (vec![good[1]], vec![bad]),
        };
        let attack = mho(17, &good[..1], &[]);
        let eve = mho(16, &[], &[]);
        let o = no_overrides();
        let rec = reconcile(
            17,
            Some(&attack),
            Some(&eve),
            Some(&gh(17, &tdg, &[], &veille)),
            &o,
        );
        assert_eq!(
            rec.issues,
            vec![Issue::Invalid {
                source: Source::Gh,
                sheet,
                reading: bad,
                reason
            }]
        );
        let line = rec
            .lines
            .iter()
            .find(|l| l.sheet == sheet && l.pct == bad.pct)
            .unwrap();
        assert_eq!(
            (line.gh, line.status, line.used),
            (Some(bad), Status::Rejected, None)
        );
        assert_eq!(rec.input(&o).unwrap().readings, good);
        if sheet.kind == Kind::Watchtower {
            assert!(rec.sync.to_mho.is_empty());
        }
    }

    #[test]
    fn test_invalid_percent() {
        assert_invalid(r(40, 3740, 4472), Sheet::watchtower(17), Invalid::Percent);
    }

    #[test]
    fn test_min_above_max() {
        assert_invalid(
            r(50, 4472, 3740),
            Sheet::watchtower(17),
            Invalid::MinAboveMax,
        );
    }

    #[test]
    fn test_out_of_bounds() {
        assert_invalid(
            r(50, 37400, 44720),
            Sheet::watchtower(17),
            Invalid::OutOfBounds,
        );
        assert_invalid(
            r(50, 374, 4472),
            Sheet::watchtower(17),
            Invalid::OutOfBounds,
        );
    }

    #[test]
    fn test_planner_not_block_rounded() {
        // J+1 readings of the J17 attack are rounded to 20.
        assert_invalid(
            r(8, 3501, 4620),
            Sheet::planner(16),
            Invalid::NotBlockRounded,
        );
    }

    #[test]
    fn test_bounds_hold_the_real_days() {
        for text in [J14, J17] {
            let parsed = parse_text(text);
            let day = parsed.day.unwrap();
            for reading in &parsed.readings {
                assert_eq!(check(Sheet::watchtower(day), *reading, 1.0), None);
            }
            for reading in &parsed.planner {
                assert_eq!(check(Sheet::planner(day - 1), *reading, 1.0), None);
            }
        }
    }

    #[test]
    fn test_incomplete_and_duplicate_entries() {
        let good = j17_today(&[33, 42, 46]);
        let mut gh_state = gh(17, &good, &[], &[]);
        gh_state.tdg.push(GhLine {
            val_pourcentage: 50,
            min_estim: Some(3740),
            max_estim: None,
        });
        gh_state.tdg.push(GhLine::from(r(46, 3712, 4490)));
        // The same reading twice is harmless.
        gh_state.tdg.push(GhLine::from(good[0]));
        let attack = mho(17, &[], &[]);
        let o = no_overrides();
        let rec = reconcile(17, Some(&attack), None, Some(&gh_state), &o);
        let sheet = Sheet::watchtower(17);
        let duplicate = |reading| Issue::Invalid {
            source: Source::Gh,
            sheet,
            reading,
            reason: Invalid::Duplicate,
        };
        assert_eq!(
            rec.issues,
            vec![
                duplicate(good[2]),
                duplicate(r(46, 3712, 4490)),
                Issue::Incomplete {
                    source: Source::Gh,
                    sheet,
                    pct: 50
                },
            ]
        );
        assert_eq!(rec.input(&o).unwrap().readings, good[..2]);
        // MHO lacks everything, but GH is in doubt.
        assert!(rec.sync.is_empty());
    }

    #[test]
    fn test_single_source_reading_breaking_nesting_is_left_out() {
        let agreed = j17_today(&[46, 54]);
        // 50 %: min 3700 below the 3712 of 46 %.
        let bad = r(50, 3700, 4472);
        let other = j17_today(&[58])[0];
        let attack = mho(17, &agreed, &[]);
        let gh_state = gh(17, &[agreed[0], bad, agreed[1], other], &[], &[]);
        let o = no_overrides();
        let rec = reconcile(17, Some(&attack), None, Some(&gh_state), &o);
        assert_eq!(
            rec.issues,
            vec![Issue::BreaksNesting {
                source: Source::Gh,
                sheet: Sheet::watchtower(17),
                reading: bad
            }]
        );
        assert_eq!(
            rec.input(&o).unwrap().readings,
            vec![agreed[0], agreed[1], other]
        );
        // 58 % is used but not copied to MHO.
        assert!(rec.sync.is_empty());
    }

    #[test]
    fn test_two_single_source_readings_breaking_each_other_are_both_left_out() {
        let mho_reading = r(46, 3712, 4494);
        let gh_reading = r(50, 3700, 4472);
        let attack = mho(17, &[mho_reading], &[]);
        let o = no_overrides();
        let rec = reconcile(
            17,
            Some(&attack),
            None,
            Some(&gh(17, &[gh_reading], &[], &[])),
            &o,
        );
        let sheet = Sheet::watchtower(17);
        assert_eq!(
            rec.issues,
            vec![
                Issue::BreaksNesting {
                    source: Source::Mho,
                    sheet,
                    reading: mho_reading
                },
                Issue::BreaksNesting {
                    source: Source::Gh,
                    sheet,
                    reading: gh_reading
                },
            ]
        );
        assert_eq!(rec.input(&o), Err(EstimationError::NoReadings));
        assert!(rec.sync.is_empty());
    }

    #[test]
    fn test_settled_conflict() {
        let agreed = j17_today(&[42, 50]);
        let mho_46 = r(46, 3712, 4494);
        // GH's min drops below 42 %'s.
        let gh_46 = r(46, 3700, 4494);
        let mho_only = j17_today(&[58])[0];
        let gh_only = j17_today(&[63])[0];
        let attack = mho(17, &[agreed[0], mho_46, agreed[1], mho_only], &[]);
        let gh_state = gh(17, &[agreed[0], gh_46, agreed[1], gh_only], &[], &[]);
        let o = no_overrides();
        let rec = reconcile(17, Some(&attack), None, Some(&gh_state), &o);
        let sheet = Sheet::watchtower(17);
        assert_eq!(
            rec.issues,
            vec![Issue::Conflict {
                sheet,
                mho: mho_46,
                gh: gh_46,
                likely_wrong: Some(Source::Gh)
            }]
        );
        assert_eq!(
            rec.input(&o).unwrap().readings,
            vec![agreed[0], mho_46, agreed[1], mho_only, gh_only]
        );
        // MHO's 58 % goes to GH; GH, in doubt, gives nothing.
        assert_eq!(rec.sync.to_gh, vec![(sheet, mho_only)]);
        assert!(rec.sync.to_mho.is_empty());
    }

    #[test]
    fn test_unsettled_conflict_stops_the_sheets_sync() {
        let agreed = j17_today(&[42, 50]);
        // Both fit between 42 % and 50 %.
        let (mho_46, gh_46) = (r(46, 3712, 4494), r(46, 3712, 4490));
        let attack = mho(17, &[agreed[0], mho_46, agreed[1], r(58, 3763, 4449)], &[]);
        let gh_state = gh(
            17,
            &[agreed[0], gh_46, agreed[1], r(63, 3791, 4449)],
            &[],
            &[],
        );
        let o = no_overrides();
        let rec = reconcile(17, Some(&attack), None, Some(&gh_state), &o);
        let line = rec.lines.iter().find(|l| l.pct == 46).unwrap();
        assert_eq!(
            (line.status, line.used),
            (Status::Conflict { likely_wrong: None }, None)
        );
        assert_eq!(rec.input(&o).unwrap().readings.len(), 4);
        assert!(rec.sync.is_empty());
    }

    #[test]
    fn test_conflict_winners_must_nest_with_each_other() {
        let agreed = j17_today(&[42, 54]);
        // 46 %: GH's min is below 42 %'s, so MHO wins. 50 %: MHO's min is above 54 %'s, so GH
        // wins. But MHO's 46 % (min 3720) and GH's 50 % (min 3715) don't nest.
        let (mho_46, gh_46) = (r(46, 3720, 4494), r(46, 3700, 4494));
        let (mho_50, gh_50) = (r(50, 3800, 4472), r(50, 3715, 4472));
        let attack = mho(17, &[agreed[0], mho_46, mho_50, agreed[1]], &[]);
        let gh_state = gh(17, &[agreed[0], gh_46, gh_50, agreed[1]], &[], &[]);
        let o = no_overrides();
        let rec = reconcile(17, Some(&attack), None, Some(&gh_state), &o);
        for pct in [46, 50] {
            let line = rec.lines.iter().find(|l| l.pct == pct).unwrap();
            assert_eq!(
                (line.status, line.used),
                (Status::Conflict { likely_wrong: None }, None)
            );
        }
        assert_eq!(rec.input(&o).unwrap().readings, agreed);
    }

    #[test]
    fn test_sync_never_writes_over_an_entry() {
        let sheet = Sheet::watchtower(17);
        let good = j17_today(&[33, 50, 58]);
        // MHO holds an invalid 50 %: GH's valid one is used but never written over it.
        let attack = mho(17, &[good[0], r(50, 4472, 3740)], &[]);
        let gh_state = gh(17, &good[1..], &[], &[]);
        let o = no_overrides();
        let rec = reconcile(17, Some(&attack), None, Some(&gh_state), &o);
        let line = rec.lines.iter().find(|l| l.pct == 50).unwrap();
        assert_eq!(
            (line.status, line.used),
            (Status::Only(Source::Gh), Some(good[1]))
        );
        assert_eq!(rec.sync.to_mho, vec![(sheet, good[2])]);
        // MHO is in doubt: its 33 % stays off GH.
        assert!(rec.sync.to_gh.is_empty());
        assert_eq!(rec.input(&o).unwrap().readings, good);
    }

    #[test]
    fn test_table() {
        let agreed = j17_today(&[42, 50]);
        let (mho_46, gh_46) = (r(46, 3712, 4494), r(46, 3700, 4494));
        let attack = mho(17, &[agreed[0], mho_46, agreed[1], r(58, 3763, 4449)], &[]);
        let gh_state = gh(
            17,
            &[agreed[0], gh_46, agreed[1], r(63, 3791, 4449)],
            &[],
            &[],
        );
        let rec = reconcile(17, Some(&attack), None, Some(&gh_state), &no_overrides());
        assert_eq!(
            rec.table(),
            "Relevés           %   MHO          GH           Statut\n\
             tour de guet J17  42  3712 - 4507  3712 - 4507  ✓\n\
             tour de guet J17  46  3712 - 4494  3700 - 4494  ✗ conflit, GH incohérent\n\
             tour de guet J17  50  3740 - 4472  3740 - 4472  ✓\n\
             tour de guet J17  58  3763 - 4449  —            MHO seul → GH\n\
             tour de guet J17  63  —            3791 - 4449  GH seul\n"
        );
        assert_eq!(rec.sheets(), [Sheet::watchtower(17)]);
        assert_eq!(
            rec.sheet_table(Sheet::watchtower(17)).lines().nth(4),
            Some("58  3763 - 4449  —            MHO seul → GH")
        );
        assert_eq!(rec.counts(), (5, 4, 4, 2));
    }

    #[test]
    fn test_messages() {
        let sheet = Sheet::watchtower(17);
        let conflict = Issue::Conflict {
            sheet,
            mho: r(42, 2101, 2690),
            gh: r(42, 2101, 2650),
            likely_wrong: Some(Source::Gh),
        };
        assert_eq!(
            conflict.to_string(),
            "42 % (tour de guet J17) : MHO 2101 - 2690 ≠ GH 2101 - 2650 — Gest'Hordes \
             incohérent avec les autres pourcentages"
        );
        let invalid = Issue::Invalid {
            source: Source::Mho,
            sheet: Sheet::planner(16),
            reading: r(8, 3501, 4620),
            reason: Invalid::NotBlockRounded,
        };
        assert_eq!(
            invalid.to_string(),
            "8 % (planificateur J16) : MHO 3501 - 4620, pas un multiple de 20"
        );
        let percent = Issue::Invalid {
            source: Source::Gh,
            sheet,
            reading: r(40, 3740, 4472),
            reason: Invalid::Percent,
        };
        assert_eq!(
            percent.to_string(),
            "40 % (tour de guet J17) : Gest'Hordes 3740 - 4472, valeur et pourcentages \
             incompatibles"
        );
    }

    #[test]
    fn test_report_survives_json() {
        let parsed = parse_text(J17);
        let attack = mho(17, &parsed.readings[..5], &[]);
        let gh_state = gh(17, &parsed.readings[3..], &[], &[r(0, 3461, 4640)]);
        let rec = reconcile(17, Some(&attack), None, Some(&gh_state), &no_overrides());
        assert!(!rec.issues.is_empty() && !rec.sync.is_empty());
        let json = serde_json::to_string(&rec).unwrap();
        assert_eq!(serde_json::from_str::<Reconciled>(&json).unwrap(), rec);
    }
}
