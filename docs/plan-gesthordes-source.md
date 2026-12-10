# Plan: reconcile MyHordes Optimizer and Gest'Hordes readings for estimation25

`/estimation25` currently reads its watchtower readings from **MyHordes Optimizer** (MHO). This
plan adds **Gest'Hordes** (GH) as a second source in order to:

1. **Compare** the two sets of readings, percentage by percentage.
2. **Complete**: feed the seed search with every valid reading either source has.
3. **Report errors**: conflicts, impossible values, a source that breaks the search.
4. **Sync**: write to each source the valid readings it's missing, without ever overwriting an
   existing entry.

Scope: `estimation25_lib` (library + CLI) and the `/estimation25` flow of DebordoLambda.

---

## 0. Background

### Gest'Hordes (from the Gest'Hordes Updater add-on v4.8.0, `contenu.js`)
| Call | Body | Response `data` |
|---|---|---|
| `POST https://gesthordes.fr/scriptTourDeGuet` | `{ "key": <userkey> }` | `{ jour, aJour, hard, tdg[], planif[], planifVeille[] }` |
| `POST https://gesthordes.fr/scriptTourDeGuet/enregistrer` | `{ "key", "jour", "tdg": {val_pourcentage, min_estim, max_estim} \| null, "planif": {…} \| null }` | `{ tourDeGuet: <same as above>, supprimeesTdg[], supprimeesPlanif[] }` |

- Envelope: `{ retour: 1, data }` on success, `{ retour: 0, lib }` or `{ success: false, status, message }` on error.
- Entries are `{ valPourcentage, minEstim, maxEstim }` (camelCase in responses, snake_case in bodies).
- An `X-Source` header is required. **Agreed with the GH dev: send the Tampermonkey userscript's
  value**, `gesthordes-userscript/<userscript version>`, with no `+firefox` / `+chrome` suffix;
  those are only added by the browser add-on. Keep it in a single constant (`gh::SOURCE_VALUE`),
  so it can be changed if the dev later asks for a value of its own.
- Only the key owner's **current town and current day**. `aJour: false` means the lists are stale.
- **One entry per percentage**, with no timestamp and no author. Entries can be typed by hand.
- **`enregistrer` writes one `tdg` and one `planif` reading per call.** The server treats what it
  receives as a reading taken in the game ("le jeu fait foi"): it **deletes** the entries that
  contradict it and returns them in `supprimeesTdg` / `supprimeesPlanif`.

### MyHordes Optimizer (public API description: `https://api.myhordesoptimizer.fr/swagger/v1/swagger.json`)
| Call | Body / response |
|---|---|
| `GET /AttaqueEstimation/Estimations/{day}?townId=` | `EstimationRequestDto` |
| `POST /AttaqueEstimation/Estimations?townId=` | `EstimationRequestDto` |

- `EstimationRequestDto` = `{ day, estim, planif, estimSouls?, planifSouls?, estimSpaLevel?, planifSpaLevel? }`.
- `estim` / `planif` are maps over a **fixed set of keys** `_0, _4, _8, _13, … _100`, i.e.
  `percent_for_rounds(0..=24)`. Each value is `{min, max}` or `null`.
- The API description declares no authentication; reads use the `Mho-Origin` header. Whether a
  POST **replaces the whole day or merges into it** is unknown (see Phase 1).
- `estimSouls` / `planifSouls` (red souls per percentage) and the spa levels are **dropped today**
  by `MhoEstimations`. They must survive any write.

### How the two sources map
| Attack | MHO | GH | GH writable? |
|---|---|---|---|
| Today (`D = jour`), watchtower | `Estimations/D` → `estim` | `tdg` | yes (`tdg`) |
| Today (`D`), planner taken on `D-1` | `Estimations/D-1` → `planif` | `planifVeille` | **no** |
| Tomorrow (`D+1`), planner taken on `D` | `Estimations/D` → `planif` | `planif` | yes (`planif`) |

So a run on attack day `D` compares three reading sets: `estim(D)`, `planif(D-1)` and, with
`--demain`, `planif(D)`.

---

## Phase 1: Prerequisites (no code)

### Gest'Hordes (you already have approval)
- [x] `X-Source`: use the Tampermonkey userscript's value (the GH dev's instruction).
- [x] Exact string, checked in the userscript itself (`enteteSource()` in
      `https://gesthordes.fr/userscript/gesthordes.user.js`, v4.8.0): `gesthordes-userscript/<version>`,
      where the version is Tampermonkey's `@version`. It falls back to plain `gesthordes-userscript`
      when no version is readable. We send `gesthordes-userscript/4.8.0`; bump it with the userscript.
- [ ] Confirm an acceptable call rate (read and write).
- [ ] **Confirm that writing readings that come from MHO through `enregistrer` is OK.** GH treats
      every write as an in-game reading and deletes contradicting entries. Ask whether synced
      entries should be marked (another route, a flag, or a distinct `X-Source`).
- [ ] Make one real read with your own key and save the response, with keys and names removed, as a
      fixture: `estimation25_lib/tests/data/gh_tdg_*.json`. Check:
  - [ ] the casing of the fields,
  - [ ] whether `null` values occur,
  - [ ] how 100% is written,
  - [ ] the error bodies (dead owner, no town, town unknown to GH),
  - [ ] the `enregistrer` response.

### MyHordes Optimizer
- [ ] **Get the MHO maintainer's OK for writes** from Debordo.
- [ ] Confirm:
  - [ ] the authentication for `POST` (only `Mho-Origin`? a userkey?),
  - [ ] whether `POST` **replaces** the day or **merges** into it,
  - [ ] what happens to `estimSouls` / `planifSouls` when they're omitted,
  - [ ] the call rate.
- [ ] Until both are confirmed, sync stays in **dry-run** mode for MHO (Phase 6).

---

## Phase 2: Library, the `gh` module (no HTTP)

**Done** (`estimation25_lib/src/gh.rs`). Notes:
- `SOURCE_VALUE` is `gesthordes-userscript/4.8.0`, the userscript's own header (Phase 1).
- Checked against userscript v4.8.0: same routes, request body `{key, jour, tdg, planif}` in
  snake_case, camelCase responses, success only when `retour === 1` with `data`, error text in `lib`.
- Parsing is lenient: numbers may come as strings, `aJour` / `hard` as `0`/`1`, a list as
  `null`. A line missing either bound is kept as a `GhLine` but gives no `Reading`.
- The tests use a body written from the add-on's code. Swap in the real fixture once captured.

**New file**: `estimation25_lib/src/gh.rs`, built like `mho.rs` (pure parsing and payloads).

```rust
pub const GH_API: &str = "https://gesthordes.fr";
pub const READ_PATH: &str = "/scriptTourDeGuet";
pub const WRITE_PATH: &str = "/scriptTourDeGuet/enregistrer";
pub const SOURCE_HEADER: &str = "X-Source";
/// Value agreed with the GH dev: the Tampermonkey userscript's. One place to change it.
pub const SOURCE_VALUE: &str = "gesthordes-userscript/4.8.0"; // the userscript's own header

#[serde(rename_all = "camelCase")]
pub struct GhLine { pub val_pourcentage: u32, pub min_estim: Option<i64>, pub max_estim: Option<i64> }

#[serde(rename_all = "camelCase")]
pub struct GhTdg { pub jour: i64, pub a_jour: bool, pub hard: bool,
                   #[serde(default)] pub tdg: Vec<GhLine>,
                   #[serde(default)] pub planif: Vec<GhLine>,
                   #[serde(default)] pub planif_veille: Vec<GhLine> }

pub struct GhWriteResult { pub state: GhTdg, pub deleted_tdg: Vec<GhLine>, pub deleted_planif: Vec<GhLine> }

pub fn read_body(user_key: &str) -> String;
pub fn write_body(user_key: &str, jour: i64, tdg: Option<Reading>, planif: Option<Reading>) -> String;
pub fn read_from_json(body: &str) -> Result<GhTdg, GhError>;      // unwraps the envelope
pub fn write_from_json(body: &str) -> Result<GhWriteResult, GhError>;
impl GhTdg { pub fn today(&self) -> Vec<Reading>; pub fn planner(&self) -> Vec<Reading>; pub fn eve_planner(&self) -> Vec<Reading>; }
```

**Tests**:
- the fixtures, and each error envelope;
- the mapping and sort order of `today` / `planner` / `eve_planner`;
- stale state (`aJour: false`) gives no readings;
- `write_body` produces snake_case fields.

---

## Phase 3: Library, writes in `mho`

`MhoEstimations` only keeps `estim` / `planif`. A write must send back everything it read.

- [x] Keep every other field: `#[serde(flatten)] extra: serde_json::Map` holds `estimSouls`,
      `planifSouls`, `estimSpaLevel`, `planifSpaLevel` and anything unknown, **verbatim**. They
      aren't used here, and typing them would add a way for reads to fail. Derive `Serialize`;
      `to_json()` gives the POST body.
- [x] `pub fn with_added(&self, estim: &[Reading], planif: &[Reading]) -> Result<MhoEstimations, MhoError>`
      fills **only keys that are `null` or missing**, and refuses any key that already holds a
      different value (`MhoError::Occupied`) or a percentage MHO has no key for.
- [x] `pub fn post_url(town_id: i64) -> String`.
- [x] Tests: a GET body survives the round trip (compared as JSON values, souls and spa levels
      included), and `with_added` never changes an existing value.
- [x] `mho::attack_input` now goes through `parse::fetched_input`, shared with `reconcile`.

---

## Phase 4: Library, the `reconcile` module (comparison and errors)

**Done** (`estimation25_lib/src/reconcile.rs`). It differs from the sketch below as follows:
- **Sheets instead of three kinds.** A `Sheet { day, kind: Watchtower | Planner }` is one kind of
  reading taken on one day. The attack of day `A` uses `watchtower(A)` and `planner(A - 1)`. GH's
  `tdg` / `planif` / `planifVeille` are `watchtower(J)` / `planner(J)` / `planner(J - 1)`, where
  `J = jour`. Sheets both sources know are compared too, so a `--demain` run (attack `D+1`, GH
  `planif` = `planner(D)`) needs no special case.
- **Signature follows `mho::attack_input`**: `reconcile(attack_day, attack, eve, gh, overrides)`,
  so callers keep fetching the same two MHO payloads. `Reconciled::input(overrides)` builds the
  search input the way `attack_input` does. Without GH, it gives the same input as before.
- `lines: Vec<Line>` (not a map, so the report serializes to JSON). Each line holds both raw
  readings, a `Status` (`Agree`, `Only`, `Conflict { likely_wrong }`, `Rejected`) and `used`, what
  the search gets.
- Extra issues: `Incomplete` (a GH line without both bounds) and `Invalid::Duplicate` (two
  different readings at one percentage in one source).
- Bounds check: `attack_range(attack day)`, widened by `day_factor × (variance + shift)` % and by
  the red-soul cap (`overrides.soul_max`). This is a provable outer bound, meant to catch typos.
- Nesting: agreed readings are checked among themselves first. Single-source readings are then
  checked against the agreed ones, then against each other. Each conflict is settled against
  what's left. Winners that don't nest with each other go back to unsettled.
- Sync rule: a source with **any** issue in a sheet (invalid, incomplete, breaks nesting, likely
  wrong in a conflict, or either side of an unsettled conflict) gives nothing from that sheet.
  A target only gets percentages where it holds no entry at all, not even an invalid one.

**New file**: `estimation25_lib/src/reconcile.rs`. This is the core of the feature: pure logic, no
I/O.

```rust
pub enum Kind { Watchtower /* estim(D) ↔ tdg */, EvePlanner /* planif(D-1) ↔ planifVeille */, Planner /* planif(D) ↔ planif */ }
pub enum Source { Mho, Gh }

pub enum Status {
    Agree,                                   // same values on both sides
    Only(Source),                            // missing on the other side
    Conflict { mho: (i64, i64), gh: (i64, i64), likely_wrong: Option<Source> },
}

pub enum Issue {                             // each issue names its source, kind and pct
    InvalidPercent,                          // pct ∉ percent_for_rounds(0..=24)
    MinAboveMax,
    OutOfBounds,                             // outside attack_range(day) × soul factor
    NotBlockRounded,                         // planner bounds not multiples of future_blocks(day)
    BreaksNesting,                           // min decreases or max increases as pct grows
    Conflict,
    Stale,                                   // GH aJour = false or a different jour
}

pub struct Reconciled {
    pub lines: BTreeMap<(Kind, u32), Status>,
    pub issues: Vec<(Source, Kind, u32, Issue)>,
    pub readings: Vec<Reading>,              // what the seed search uses (estim(D) + GH tdg)
    pub planner: Vec<Reading>,               // planif(D-1) + planifVeille (or planif(D) with --demain)
    pub sync: SyncPlan,
}

pub struct SyncPlan { pub to_mho: Vec<(Kind, Reading)>, pub to_gh: Vec<(Kind, Reading)> }

pub fn reconcile(day: i64, mode: AttackMode, mho_today: Option<&MhoEstimations>,
                 mho_eve: Option<&MhoEstimations>, gh: Option<&GhTdg>, overrides: &InputOverrides) -> Reconciled;
```

### Rules
1. **Check each reading on its own**:
   - its percentage must be one of `percent_for_rounds(0..=24)`;
   - `min ≤ max`;
   - it must be within the day's theoretical bounds (`attack_range`), times the soul factor;
   - planner readings must be multiples of `future_blocks(day)`.

   A reading that fails is reported and **left out** of everything else.
2. **Compare by `(kind, pct)`** and classify as `Agree`, `Only(source)` or `Conflict`.
3. **Settle conflicts with the nesting rule**: as the percentage grows, `min` never decreases and
   `max` never increases (for the same kind and the same soul factor).
   - The candidate that breaks nesting with the readings around it is `likely_wrong`.
   - If both fit, or neither does, `likely_wrong = None` and the percentage is left out of the
     search.
4. **Search input**: every `Agree` reading, plus every valid `Only` reading, plus each conflict's
   winner when there is one.
5. **Sync plan**: every valid `Only(source)` line goes to the *other* source, except:
   - when the line's kind has an unsettled conflict (don't spread doubt);
   - `EvePlanner` to GH, which can't be written;
   - anything not on the key owner's current day when the target is GH.

   **Never overwrite**: a percentage that exists on the target, even with another value, is a
   conflict, never a sync.

### Tests
- one test per issue type;
- disjoint sets, duplicates, a settled conflict, an unsettled conflict;
- the sync plan never contains a percentage the target already has;
- **property test**: split one real day's readings between the two sources (with an overlap), and
  the reconciled input equals the original set;
- **parity**: the J17 day (seed `0x9e76c676`) split between MHO and GH still pins the same seed.

---

## Phase 5: Seed search gate and diagnosis

Writing to other people's data needs a stronger check than local rules.

- [x] **Gate**: run the sync only once the reconciled input **solves the seed**: exactly one
      compatible run, the case where the result shows no "N runs compatibles".
      → `Diagnosis::allows_sync()` (only `Solved`). Several runs give `Consistent { runs }`: no
      sync yet, and no diagnosis needed.
- [x] **Diagnosis**: if the reconciled input finds **zero seeds**, re-run the search with MHO only
      and with GH only. A source that alone finds seeds while the merged set doesn't means the
      other source holds a wrong reading. Report it as an error and skip the sync. This costs up to
      2 extra fan-outs, only in that case.
      → `Reconciled::source_input(source)` (that source's valid readings, nesting not checked) and
      `Diagnosis::new(runs, mho, gh)`: `Solved`, `Consistent { runs }`, `Wrong(source)`,
      `Disagree` (each alone finds seeds, not together) or `Inconsistent`.
      A source's readings are searched alone (`Reconciled::source_check`) only if:
      1. they differ from the reconciled readings (otherwise they find no seed either);
      2. they span **more than 7 distinct percentages** (`MIN_SOLVING_READINGS = 8`): fewer can't
         pin the seed, so their search finds seeds whatever the values and proves nothing. Such a
         source's outcome stays unknown, not clean.
      `Reconciled::diagnose(overrides, search)` does it all for a caller that can search
      synchronously (the CLI); the bot plans the fan-outs from `source_check`.
- [ ] **Optional, exact verdict** (not done: the search would have to record the seed, not only
      count it per window): when exactly one seed remains, keep its window (seed, initial
      offsets, targets) in the `Summary`. Today `Summary` only keeps the count, since #16. Replay
      `php_path` + `displayed_range` at every percentage. Any reading on either side that differs
      from the replay is **certainly wrong**: report it with the expected value.

---

## Phase 6: Sync (writing to both sides)

### General rules
- [x] Modes: `off` | `dry` (default) | `on`.
  - **CLI**: `--sync off|dry|on`.
  - **Bot**: a per-user setting, chosen at `/register-key` (consent) and changeable later.
- [x] Sync only after the Phase 5 gate passes, using the `SyncPlan` from Phase 4.
- [x] **Idempotent**: re-reading both sources after a sync must produce an empty `SyncPlan`.
- [ ] Throttle calls to the agreed rates, with retries plus backoff on 5xx/timeouts. **Never
      retry a write whose outcome is unknown without reading again first.**

**Done** (`estimation25_lib/src/sync.rs`), with these choices:
- No HTTP in the library: the caller gives a `Transport` (4 calls: `get_mho`, `post_mho`,
  `read_gh`, `write_gh`, async so the bot can use its async reqwest; the CLI's blocking calls run
  through `run_blocking`). `sync(rec, diagnosis, mode, transport) -> SyncReport`, whose `Display`
  is the French report.
- **No retry at all**: a failed call stops the writes to that target and is reported. A sync
  writes at most ~15 entries, so no throttle either; to add once the rates are agreed.
- Each target is read again right before writing: an entry added in the meantime at that
  percentage is never written over (`refused`), the same value is skipped.
- `MHO_WRITES_ALLOWED = false`: MHO stays simulated even in `on` mode until its maintainer
  approves (Phase 1); the report says `écriture pas encore autorisée`.
- `diagnose` now takes the runs of the search already done on the reconciled readings, so it
  never searches them twice (0 extra search when solved, at most 2 otherwise).

### To MHO (`to_mho`)
1. `GET` the payload of the day again (`Estimations/D` or `D-1`, depending on the kind).
2. `with_added(...)` builds the new payload, keeping souls, spa levels and unknown fields.
3. `POST /AttaqueEstimation/Estimations?townId=` with that **full** payload.
4. `GET` again and check that each added percentage is there and nothing else changed. Otherwise,
   report a sync error.

Done. The `GET` after the write also runs when the `POST` failed: its outcome is unknown, the
report then lists what did land.

### To GH (`to_gh`)
1. Pair the readings: one `Watchtower` + one `Planner` per `enregistrer` call (either can be `null`).
2. After each call, check `supprimeesTdg` / `supprimeesPlanif`.
   - **They must be empty.** A deletion means GH dropped an entry that disagreed with the write.
   - If not, **stop the sync** and report the deleted entries.
3. The last response holds GH's new state. Check that the added percentages are there.

Done, checking each response (not only the last). On top of that, **before** writing, a reading
that doesn't nest with an entry GH already holds in that sheet is not sent (`contradicting`):
GH would delete that entry. The deletion check after the write stays for GH's other reasons.

### Report
- In dry-run mode: `Synchro (simulation) : 3 relevés à ajouter sur MHO (42 %, 46 %, 50 %), 2 sur Gest'Hordes (…)`.
- In on mode: what was written, what was refused, and why.

Done, one line per target, percentages grouped by sheet:
`🔄 MHO (simulation) : 2 relevés à ajouter (tour de guet J17 : 42 %, 50 %)`,
`🔄 Gest'Hordes : 3 relevés ajoutés (…)`, then `-# … ignoré : Gest'Hordes a entre-temps un autre
relevé à ce pourcentage (…)`, `-# … non écrit, pour éviter que Gest'Hordes ne supprime des relevés
incohérents (…)`, `⚠️ Gest'Hordes : synchro arrêtée, <raison>`. Unsolved: the diagnosis, e.g.
`🔄 3 runs compatibles, seed pas encore trouvée : pas de synchro.`

---

## Phase 7: CLI (`estimation25_lib/src/bin/estimation25.rs`)

- [x] `--api` now reads MHO **and** GH. GH needs `--userkey` / `MH_USER_KEY`; without a key, the
      CLI reads MHO only and says so.
- [x] New option `--sources mho|gh|all` (default `all`).
- [x] Print the reconciliation table before the search:

  ```
  Kind         %    MHO            GH             Status
  Tour de guet 33   2047 - 2749    2047 - 2749    ✓
  Tour de guet 38   —              2081 - 2712    GH only → to MHO
  Tour de guet 42   2101 - 2690    2101 - 2650    ✗ conflict (GH breaks nesting)
  ```
- [x] New option `--sync off|dry|on`. Add a `--sync-only` mode that compares and syncs without the
      full search, with the gate falling back to the Phase 4 rules.
- [x] Update the usage text and README.

**Done**, except `--sync-only`: the sync needs the seed solved, so it needs the search. Notes:
- The table is `Reconciled::table()` (columns `Relevés  %  MHO  GH  Statut`), printed on stderr
  with the issues before the search. The bot can reuse it for a "Voir le détail" button.
- GH is read only for the key owner's own town (no `--town_id`, or the owner's): GH gives no other
  town. A GH read failure is not fatal, the CLI goes on with MHO alone.
- After the search: no seed → the diagnosis (up to 2 searches of one source alone), then the
  sync report. A partial search (`--seeds`) skips both.
- The usage text is updated; the README doesn't cover the CLI, `.github/copilot-instructions.md`
  does.

---

## Phase 8: Discord bot (`/estimation25`)

**Done**, with these choices (details below each section):
- `EstimationSource::Api { town_id, day, pandemonium, gesthordes }`: the receiver sets
  `gesthordes` when the town is the one of the caller's key (no per-user "GH off" setting).
- The report (`debordo_lib::estimation::ApiReport`: reconciliation, unread source, sync mode,
  overrides) is stored in its **own item** (`{run_id}#report`, same table and TTL): the run item
  is updated by 128 parts several times, and DynamoDB bills a write by the item's size.
- The diagnosis runs one **search run per source** (`{run_id}-mho`, then `{run_id}-gh`), each
  with its parts, watchdog and "Annuler" button, through `SearchPurpose::Diagnose` on the part
  jobs (no separate `Diagnose` stage). Its last part posts the verdict.
- The worker reads the key and the sync mode from DynamoDB in the plan stage (to read GH), and
  the key again in the last part only to write to GH. Receiver and worker share one IAM role, so
  the worker already may read the key table and the SSM secret; the dev worker now gets
  `USER_TABLE_NAME`.

### Job and state
- [x] `EstimationSource::Mho` becomes `EstimationSource::Api { town_id, day, pandemonium, sources }`.
      Add `#[serde(alias = "Mho")]` so jobs queued during the deploy still decode.
- [x] **Plan stage** (`resolve_readings`):
  - Fetch `MHO(D)`, `MHO(D-1)` and `GH` in parallel with `tokio::join!`.
  - Read GH only when the run targets the key owner's town and current day, and the user hasn't
    turned GH off.
  - Run `reconcile`, and store the `Reconciled` report (issues + `SyncPlan`) in the run's DynamoDB
    item next to the config.
- [x] **Last part** (the one that posts the result):
  - Read the report back, apply the Phase 5 gate, and run the Phase 6 sync if the user's mode
    allows it.
  - Add the comparison and sync sections to the message.
  - The diagnosis re-runs (Phase 5) are planned by that same last part as a follow-up stage
    (`EstimationStage::Diagnose`).
- [x] **User key**: never put it in SQS. The worker reads it from DynamoDB (`get_user_key`) using
      `user_id`. Check the worker's IAM role can read the key table and the SSM parameter, and add
      them to `infra` if not.

### Messages (in French)
- [x] Result header: `Relevés : 11 (MHO 9, Gest'Hordes 6, en commun 4)`.
- [x] Section `⚠️ Écarts`: one line per issue, e.g.
      `42 % (tour de guet) : MHO 2101-2690 ≠ GH 2101-2650 — GH incohérent avec 38 %/46 %`.
- [x] Section `🔄 Synchro`: written, refused (with the reason), or simulation only.
- [x] Button `Voir le détail` showing the full reconciliation table, as the CLI prints it.
- [x] When a source is down: `Gest'Hordes injoignable — relevés MHO seuls` (never fatal).

Done. The header and the sources' lines go after the result, as `-#` lines; at most 6 issues,
the rest behind the button. The sync lines only show when there was something to give a source.
"Voir le détail" answers privately: every issue, then one table per sheet as embeds (a message
holds 2000 characters, a full day's tables about 5000). MHO down is not fatal either when GH
was read: `MyHordes Optimizer injoignable — relevés Gest'Hordes seuls`.

### Consent and settings
- [x] Update the `/register-key` text: the key is used to read **and write** the town's watchtower
      readings on Gest'Hordes (and on MHO if it requires the key).
- [x] Command `/estimation25-sync mode:off|dry|on`, stored with the user's key.
- [x] A user must turn sync on themselves. It stays in `dry` mode by default.

Done. The mode is stored as `sync_mode` in the key's item, written by reading the item and
putting it back conditioned on the key (no new IAM action). Registering a key again replaces the
item, so the mode goes back to `dry`.

### Tests
- [ ] `resolve_readings` with mocked HTTP (or parsing split from HTTP):
  - MHO only, GH only, both;
  - GH down, GH stale;
  - a conflict, a sync in dry-run mode.
- [x] The report survives the DynamoDB round trip.
- [x] Old `Mho` jobs still deserialize.

The reconciliation, the sync and the messages are tested in the library and in
`src/estimation.rs`; `resolve_readings` itself (HTTP and DynamoDB) is only tried on the dev bot.

---

## Phase 9 (optional): the 100% reading from the MyHordes API

When `maxed: true`, the MyHordes JSON API's `estimations` (and `estimationsNext`) range **is the
24-round reading**. That makes it an authoritative **referee** at 100%.

- [ ] `src/myhordes.rs`: change the fields to
      `estimations.fields(min,max,maxed),estimationsNext.fields(min,max,maxed)`.
- [ ] In `reconcile`, add `Source::Game` at `pct = 100`. It wins every conflict there and is synced
      to both sources when they lack it.

---

## Order and definition of done

1. Phase 1 (approvals and fixtures).
2. Phases 2 → 3 → 4 → 5 (library, fully unit-tested, no network).
3. Phase 7 (CLI): use it in `dry` mode on live towns for a few days and review every reported issue
   by hand.
4. Phase 8 (bot) in `dry` mode. Turn `on` only for GH first, then for MHO once Phase 1 is settled.
5. Phase 9 as a follow-up.

Done when:
- `cargo test --workspace` passes.
- On real days, the reconciled run pins the seed at a lower percentage, or with fewer seeds left,
  than MHO alone.
- Every conflict reported over the trial period was correct when checked by hand.
- A sync never changes an existing entry on either side (checked by re-reading after each write).
- One source being down never breaks a run that the other source alone would have solved.

## Risks
- **Writes spreading errors**: a valid-looking but wrong hand-typed entry copied to the other
  source. Covered by the strict checks (Phase 4), the seed gate (Phase 5), never overwriting, and
  stopping on `supprimees*`.
- **GH deleting entries**: `enregistrer` drops contradicting entries. Only write when there's no
  conflict, and stop the sync at the first deletion.
- **MHO POST semantics**: until Phase 1 settles them, a POST could wipe a day's readings or souls.
  Always send the full re-read payload, and keep MHO in `dry` mode until confirmed.
- **Same key everywhere**: the GH key is the player's MyHordes external ID, which is the same for
  every app. Keep it encrypted at rest, never log it, never put it in SQS.
- **Red souls during the day**: they rescale the bounds and can trigger nesting errors. Watch the
  issue reports during the trial and relax that check to a warning if needed.
- **Format drift**: GH's routes are made for its own add-on. Keep the fixtures and fail soft.
