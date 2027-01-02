// SPDX-License-Identifier: AGPL-3.0-or-later

//! The Postgres arms of the dual-dialect query layer, executed.
//!
//! Production runs Postgres. Most workspace tests run SQLite only, so
//! a defect confined to a `is_pg` branch — a placeholder index, a missing cast,
//! `RETURNING` versus `last_insert_rowid()` — compiles, passes clippy, and
//! ships without anything having run it. This file is where those branches are
//! run. GitHub authorization also uses this dual-backend harness in
//! `crates/trakkt-github/src/authorization.rs`.
//!
//! Every test below is declared with
//! [`dual_backend_test!`](trakkt_core::dual_backend_test), which expands one
//! body into two tests: `<name>::sqlite`, which always runs, and
//! `<name>::postgres`, which is `#[ignore]`d so that a machine with no Postgres
//! reports `ignored` rather than a green tick for a path it never touched. Run
//! the Postgres half with:
//!
//! ```text
//! cargo test -p trakkt-server --test postgres_dialect -- --include-ignored
//! ```
//!
//! See `crates/trakkt-core/src/test_helpers/dual_backend.rs` for the harness and
//! `docs/CODING_STANDARDS.md`, "The Postgres dialect suite", for the container.
//!
//! # Why this file lives in `apps/server`
//!
//! It needs `trakkt-auth`'s services *and* `trakkt-core`'s `test-helpers`
//! feature at once. `trakkt-auth` depends on `trakkt-core`, so the helpers
//! cannot call back into the services, and `trakkt-auth` does not enable the
//! feature. `trakkt-server` already depends on both — the same reason
//! `cascade_delete_sync.rs` is here — so nothing has to be rearranged to make
//! the pair reachable from one test body.

pub mod common;
#[path = "postgres_dialect/web_session.rs"]
mod web_session;
#[path = "postgres_dialect/mcp_sign_in.rs"]
mod mcp_sign_in;
pub mod server_pages;
mod sign_in_support;

use std::collections::{BTreeSet, HashMap};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};

use futures_util::FutureExt;

use trakkt_auth::sync_log_service::{get_entries_since, write_sync_entry_in_tx, SyncAudience};
use trakkt_core::db::in_clause_placeholders;
use trakkt_core::test_helpers::dual_backend::{
    clear_sync_log_rejection, database_exists, on_postgres, reject_sync_log_inserts,
    reject_sync_log_inserts_of_type,
};
use trakkt_core::test_helpers::{seed_team, seed_user, seed_workspace, test_pool};
use trakkt_core::{
    db_execute, db_fetch_all, db_fetch_scalar, dual_backend_test, sql_compat, tx_execute,
    tx_fetch_all, tx_fetch_one, tx_fetch_optional, tx_fetch_scalar, tx_with, DbPool,
};
use trakkt_types::enums::{ActionSource, FavoriteTarget};
use trakkt_types::models::{CreateIssueParams, Issue, IssueUpdate};
use trakkt_types::sync::{entity_types, SyncActionType};

const USER: &str = "usr_dialect";
const WORKSPACE: &str = "ws_dialect";
const TEAM: &str = "team_dialect";
const TEAM_KEY: &str = "DIA";

/// The tenancy rows and default statuses every service call below needs.
///
/// The tenancy comes from `trakkt_core::test_helpers`, which asks the pool which
/// backend it is and picks the dialect's `NOW()`/boolean literals accordingly —
/// so the same three calls seed either half of the pair. The statuses come from
/// the real `status_service`, because `create_issue` resolves a default status
/// and a hand-written INSERT here would seed a set the product never produces.
async fn seed_tenancy(db: &DbPool) {
    seed_user(db, USER, "dialect@example.test")
        .await
        .expect("seed the workspace owner");
    seed_workspace(db, WORKSPACE, USER)
        .await
        .expect("seed the workspace and the owner's membership");
    seed_team(db, TEAM, WORKSPACE, TEAM_KEY)
        .await
        .expect("seed the team issues are numbered within");
    trakkt_auth::status_service::seed_default_statuses(db, WORKSPACE)
        .await
        .expect("seed the default statuses create_issue resolves against");
}

/// Create one issue through the real service.
async fn create_issue(db: &DbPool, title: &str) -> Issue {
    trakkt_auth::issue_service::create_issue(
        db,
        &CreateIssueParams {
            workspace_id: WORKSPACE.to_owned(),
            team_id: TEAM.to_owned(),
            creator_id: USER.to_owned(),
            title: title.to_owned(),
            description: Some(format!("the body of {title}")),
            priority: 0,
            assignee_id: None,
            due_date: None,
            label_ids: Vec::new(),
            project_id: None,
            milestone_id: None,
            estimate: None,
        },
        None,
    )
    .await
    .expect("create the issue the rollback assertions are made against")
}

// ─── Migrations ──────────────────────────────────────────────────────────────

dual_backend_test! {
    /// Every migration file on this backend's side is recorded as applied.
    ///
    /// The pool is opened by `DbPool::connect`, which is the same call — over
    /// the same directory — the server makes at startup, so this asserts the
    /// production migration path ran to completion rather than that some
    /// approximation of the schema exists. TRA-9989 shipped a Postgres
    /// migration nothing could run; on the Postgres half this fails on that
    /// migration rather than in production.
    ///
    /// Comparing the recorded versions against the directory listing, rather
    /// than against a count baked in here, means a new migration needs no edit
    /// to this test and a migration that silently never ran still fails it.
    async fn every_migration_file_is_recorded_as_applied(db) {
        let is_pg = db.is_postgres();
        let dir = if is_pg { "migrations" } else { "migrations-sqlite" };
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(dir);

        let mut on_disk: Vec<i64> = std::fs::read_dir(&path)
            .unwrap_or_else(|e| panic!("reading the migration directory {}: {e}", path.display()))
            .map(|entry| {
                entry.unwrap_or_else(|e| {
                    panic!("reading an entry of {}: {e}", path.display())
                })
            })
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "sql"))
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let (version, _) = name.split_once('_').unwrap_or_else(|| {
                    panic!("migration {name} has no <version>_<description>.sql version prefix")
                });
                version.parse::<i64>().unwrap_or_else(|e| {
                    panic!("migration {name} has a non-numeric version prefix {version:?}: {e}")
                })
            })
            .collect();
        on_disk.sort_unstable();

        assert!(
            !on_disk.is_empty(),
            "no .sql files found in {} — this assertion cannot guard a directory it \
             cannot see",
            path.display()
        );

        // `success` is BOOLEAN on Postgres and INTEGER on SQLite, so the literal
        // it is compared against is dialect-dependent like every other one here.
        #[derive(sqlx::FromRow)]
        struct VersionRow {
            version: i64,
        }
        let sql = format!(
            "SELECT version FROM _sqlx_migrations WHERE success = {} ORDER BY version",
            sql_compat::bool_true(is_pg)
        );
        let applied: Vec<i64> = trakkt_core::db_fetch_all!(db, VersionRow, &sql)
            .expect("read the versions sqlx recorded as applied")
            .into_iter()
            .map(|row| row.version)
            .collect();

        assert_eq!(
            applied, on_disk,
            "every migration in {} must be recorded as applied by DbPool::connect; \
             a version present on disk and missing here never ran",
            path.display()
        );
    }
}

// ─── write_sync_entry_in_tx: RETURNING sync_id / last_insert_rowid() ─────────

dual_backend_test! {
    /// The id `write_sync_entry_in_tx` hands back addresses the row that
    /// committed.
    ///
    /// This is the assertion the Postgres `RETURNING sync_id` arm has never had
    /// run against it. Asserting the id is merely non-zero would pass for any
    /// id the database felt like returning; reading `entity_id` back *by* that
    /// id is what makes it a statement about the committed row. Two entries in
    /// one transaction, so an arm that returned a stale or shared id — the
    /// failure mode `last_insert_rowid()` has on a pool with more than one
    /// connection — cannot satisfy both.
    async fn sync_entry_id_addresses_the_committed_row(db) {
        seed_tenancy(db).await;

        let mut tx = db.begin().await.expect("open the transaction both entries are written on");
        let first = write_sync_entry_in_tx(
            &mut tx,
            entity_types::ISSUE,
            "iss_first",
            WORKSPACE,
            SyncAudience::Workspace,
            SyncActionType::Insert,
            Some(serde_json::json!({ "title": "first" })),
        )
        .await
        .expect("write the first sync entry on the open transaction");
        let second = write_sync_entry_in_tx(
            &mut tx,
            entity_types::ISSUE,
            "iss_second",
            WORKSPACE,
            SyncAudience::Workspace,
            SyncActionType::Update,
            Some(serde_json::json!({ "title": "second" })),
        )
        .await
        .expect("write the second sync entry on the open transaction");
        tx.commit().await.expect("commit both entries");

        assert_ne!(
            first, second,
            "each entry in one transaction must be given its own id"
        );

        for (sync_id, expected_entity) in [(first, "iss_first"), (second, "iss_second")] {
            let entity_id: String = db_fetch_scalar!(
                db,
                String,
                "SELECT entity_id FROM sync_log WHERE sync_id = $1",
                sync_id
            )
            .expect("read the committed sync_log row the returned id names");
            assert_eq!(
                entity_id, expected_entity,
                "sync_id {sync_id} must address the row it was returned for — a \
                 client told to resume from an id belonging to a different row \
                 skips everything between"
            );
        }

        // The ids are also what a reconnecting client resumes from, so they have
        // to be readable through the production delta read, not only by direct
        // lookup.
        let entries = get_entries_since(db, WORKSPACE, USER, first - 1, 10)
            .await
            .expect("replay the delta a reconnecting client would receive");
        let seen: Vec<(i64, &str)> = entries
            .iter()
            .map(|action| (action.sync_id, action.entity_id.as_str()))
            .collect();
        assert_eq!(
            seen,
            vec![(first, "iss_first"), (second, "iss_second")],
            "the delta read must return both committed entries under the ids \
             write_sync_entry_in_tx returned"
        );
    }
}

// ─── The rollback contract ───────────────────────────────────────────────────

dual_backend_test! {
    /// A `sync_log` insert that fails takes the mutation down with it.
    ///
    /// The injection is a real trigger installed by
    /// `dual_backend::reject_sync_log_inserts`, and it is the one genuinely
    /// dialect-specific piece: SQLite raises with `RAISE(ABORT, …)` from a
    /// `BEGIN … END` trigger body, Postgres with `RAISE EXCEPTION` from a
    /// `plpgsql` trigger function. The service is untouched and knows nothing
    /// about either — the failure reaches it as an ordinary sqlx error from a
    /// real schema object.
    ///
    /// What is asserted is the same on both: the caller sees the failure, and
    /// the title is unchanged. A committed title change with no `sync_log` row
    /// to replay it is invisible to every future delta, so every other client
    /// would keep showing the old title forever.
    async fn a_rejected_sync_entry_rolls_back_the_issue_update(db) {
        seed_tenancy(db).await;
        let issue = create_issue(db, "Original title").await;

        reject_sync_log_inserts(db).await;

        let err = trakkt_auth::issue_service::update_issue(
            db,
            WORKSPACE,
            TEAM_KEY,
            issue.number,
            &IssueUpdate {
                title: Some("Renamed".to_string()),
                ..Default::default()
            },
            Some(USER),
            ActionSource::User,
            None,
            None,
        )
        .await
        .expect_err("an update whose sync entry cannot be written must fail");

        assert!(
            err.to_string().contains("sync_log insert rejected"),
            "the caller must see the sync entry failure rather than a swallowed \
             warning; got: {err}"
        );

        let title: String = db_fetch_scalar!(
            db,
            String,
            "SELECT title FROM issues WHERE issue_id = $1",
            &issue.issue_id
        )
        .expect("read the issue's title back after the failed update");
        assert_eq!(
            title, "Original title",
            "the title change must be rolled back — a committed change with no \
             sync entry never reaches another client"
        );

        let orphans: i64 = db_fetch_scalar!(
            db,
            i64,
            "SELECT COUNT(*) FROM sync_log WHERE entity_id = $1 AND action = $2",
            &issue.issue_id,
            "update"
        )
        .expect("count the update's sync entries");
        assert_eq!(
            orphans, 0,
            "the rejected insert must leave no partial entry behind"
        );
    }
}

// ─── The 60 SQLite-only rollback tests: the decision, and the evidence ───────
//
// `crates/trakkt-auth/src/sync_log_service.rs` holds 60 tests of the form
// `*_rolls_back_when_*_sync_entry_cannot_be_written`, all of them SQLite-only.
// TRA-10001 converted none of them. That is a decision rather than an omission,
// so here is what it rests on.
//
// The contract those 60 assert — the mutation and its `sync_log` entry commit
// or roll back together — reaches the database in three shapes, and the two
// dialects behave differently in exactly one place: SQLite's `RAISE(ABORT)`
// fails one statement and leaves the transaction usable, while Postgres's
// `RAISE EXCEPTION` poisons it and rejects everything after with `25P02
// in_failed_sql_transaction` (see `reject_sync_log_inserts`). All three shapes
// already run on Postgres, in this file:
//
//   1. Blanket trigger, rejection on the mutation's *first* entry. 52 of the 60
//      are this. From the service's point of view the dialects are then
//      indistinguishable: the error arrives from the first write, `?`
//      propagates it, and no further statement is issued on the transaction.
//      `a_rejected_sync_entry_rolls_back_the_issue_update` runs it.
//   2. Narrowed trigger, rejection after an earlier entry was *accepted* — the
//      shape where the poisoning above is reachable at all. The other 8 are
//      this. `a_rejected_favorite_entry_rolls_the_project_delete_back` runs it.
//   3. Rejection after the statement has already fired `ON DELETE CASCADE`, so
//      what must unwind includes rows no service names and only the schema
//      knows about. `a_rejected_entry_of_any_type_rolls_the_whole_project_cascade_back`
//      runs it, five times over, one per entity type `delete_project` writes,
//      asserting the cascaded members, milestones and updates are all restored.
//
// A converted 61st test would therefore re-execute one of three code paths with
// a different fixture. `docs/CODING_STANDARDS.md` is explicit that a sweep like
// that "cannot distinguish 'all six covered' from 'one covered five times'",
// and the same objection applies whichever way the sweep is pointed.
//
// A candidate was written and discarded rather than assumed away: `delete_team`
// is another write path whose transaction cascades, and its rollback body was
// built here, passed on both backends, and was then removed because the claim
// it would have carried — that the cascade unwinds on Postgres — is what (3)
// above already establishes. What is left over is `delete_team`'s issue
// reassignment and its `users.default_team_id` clear, which are an UPDATE and a
// DELETE rolling back, and no dialect disagrees about that.
//
// There is a second, independent obstacle worth recording, because it is what
// makes "convert them all later" more than an afternoon. Every one of the 60
// hangs off `two_user_workspace()`, which hardcodes
// `DbPool::connect("sqlite::memory:")` and inserts rows omitting `created_at`,
// `role` and `active` on the strength of SQLite's column defaults. Porting them
// means re-seeding through `trakkt_core::test_helpers`, whose helpers ask the
// pool which dialect it is — 60 fixtures rewritten, to re-run three paths.
//
// What would change this: a rollback whose *extent* is decided by something the
// two dialects can still disagree about. The `ON DELETE` actions are the live
// example, and the structural check below is what keeps them in step; if it
// ever has to grow another documented exception, the rollback that depends on
// that key earns a body here.

// ─── The six tx_* macros ─────────────────────────────────────────────────────

/// A `sync_log` row as the transaction macros read it back.
///
/// `data` is cast to TEXT by every query below, because on Postgres it is JSONB
/// and sqlx does not decode that into `String` without the cast
/// (`docs/CODING_STANDARDS.md`).
#[derive(sqlx::FromRow, Debug, PartialEq, Eq)]
struct SyncLogProbe {
    entity_id: String,
    action: String,
    data: Option<String>,
}

impl SyncLogProbe {
    /// The `data` column parsed back into a JSON value.
    ///
    /// Compared as a value, never as bytes. Postgres stores JSONB parsed and
    /// re-serialises it on the way out, so a payload written as
    /// `{"title":"alpha"}` reads back as `{"title": "alpha"}`; SQLite stores the
    /// TEXT verbatim and returns exactly what went in. The bytes therefore
    /// legitimately differ between the two halves of every pair, and only the
    /// decoded value is a thing both backends can be held to. Production agrees:
    /// `SyncLogRow::into_sync_action` parses this column rather than comparing
    /// it.
    fn payload(&self) -> Option<serde_json::Value> {
        self.data.as_deref().map(|raw| {
            serde_json::from_str(raw)
                .unwrap_or_else(|e| panic!("parsing the sync_log data column {raw:?}: {e}"))
        })
    }
}

dual_backend_test! {
    /// All six `tx_*` macros, on one open transaction, on both backends.
    ///
    /// `tx_execute!`, `tx_fetch_one!`, `tx_fetch_optional!`, `tx_fetch_all!`,
    /// `tx_fetch_scalar!` and `tx_with!` each expand to a two-arm match, and
    /// until this ran the Postgres arm of all six was dead code in every test.
    /// They are exercised together on a single transaction rather than one per
    /// test because that is how services use them, and because it also asserts
    /// that each one leaves the transaction usable by the next.
    async fn the_six_tx_macros_round_trip_on_an_open_transaction(db) {
        seed_tenancy(db).await;

        let is_pg = db.is_postgres();
        let now = sql_compat::now(is_pg);
        let data_expr = sql_compat::cast_to_json(is_pg, "$5");
        let data_as_text = sql_compat::cast_to_text(is_pg, "data");

        let insert = format!(
            "INSERT INTO sync_log (entity_type, entity_id, workspace_id, action, data, created_at) \
             VALUES ($1, $2, $3, $4, {data_expr}, {now})"
        );

        let mut tx = db.begin().await.expect("open the transaction the six macros run on");

        // 1. tx_execute!
        for (entity_id, action, payload) in [
            ("iss_alpha", "insert", r#"{"title":"alpha"}"#),
            ("iss_beta", "update", r#"{"title":"beta"}"#),
        ] {
            let result = tx_execute!(
                &mut tx,
                &insert,
                entity_types::ISSUE,
                entity_id,
                WORKSPACE,
                action,
                payload
            )
            .expect("insert a probe row on the open transaction");
            assert_eq!(
                result.rows_affected(),
                1,
                "tx_execute! must report the one row it inserted"
            );
        }

        // 2. tx_fetch_scalar!
        let count: i64 = tx_fetch_scalar!(
            &mut tx,
            i64,
            "SELECT COUNT(*) FROM sync_log WHERE workspace_id = $1",
            WORKSPACE
        )
        .expect("count the probe rows on the open transaction");
        assert_eq!(count, 2, "tx_fetch_scalar! must see both uncommitted inserts");

        // 3. tx_fetch_one!
        let select_one = format!(
            "SELECT entity_id, action, {data_as_text} AS data FROM sync_log WHERE entity_id = $1"
        );
        let alpha: SyncLogProbe = tx_fetch_one!(&mut tx, SyncLogProbe, &select_one, "iss_alpha")
            .expect("fetch the alpha probe row on the open transaction");
        assert_eq!(
            (alpha.entity_id.as_str(), alpha.action.as_str()),
            ("iss_alpha", "insert"),
            "tx_fetch_one! must return the row it was asked for"
        );
        assert_eq!(
            alpha.payload(),
            Some(serde_json::json!({ "title": "alpha" })),
            "tx_fetch_one! must return the JSON payload as written"
        );

        // 4. tx_fetch_optional! — present, then absent.
        let beta: Option<SyncLogProbe> =
            tx_fetch_optional!(&mut tx, SyncLogProbe, &select_one, "iss_beta")
                .expect("look for the beta probe row on the open transaction");
        assert_eq!(
            beta.map(|row| row.action),
            Some("update".to_string()),
            "tx_fetch_optional! must find a row that exists"
        );

        let missing: Option<SyncLogProbe> =
            tx_fetch_optional!(&mut tx, SyncLogProbe, &select_one, "iss_nonexistent")
                .expect("look for a row that was never inserted");
        assert!(
            missing.is_none(),
            "tx_fetch_optional! must return None rather than erroring on no rows"
        );

        // 5. tx_fetch_all!
        let select_all = format!(
            "SELECT entity_id, action, {data_as_text} AS data FROM sync_log \
             WHERE workspace_id = $1 ORDER BY entity_id"
        );
        let all: Vec<SyncLogProbe> =
            tx_fetch_all!(&mut tx, SyncLogProbe, &select_all, WORKSPACE)
                .expect("fetch every probe row on the open transaction");
        assert_eq!(
            all.iter().map(|row| row.entity_id.as_str()).collect::<Vec<_>>(),
            vec!["iss_alpha", "iss_beta"],
            "tx_fetch_all! must return both rows in the requested order"
        );
        assert_eq!(
            all.iter().map(SyncLogProbe::payload).collect::<Vec<_>>(),
            vec![
                Some(serde_json::json!({ "title": "alpha" })),
                Some(serde_json::json!({ "title": "beta" })),
            ],
            "tx_fetch_all! must carry each row's own payload"
        );

        // 6. tx_with! — the runtime-bind form. `in_clause_placeholders` numbers
        //    the binds `$1, $2`, which is exactly the numbering a Postgres-only
        //    off-by-one would break; SQLite accepts either numbering, so this
        //    arm is the one that can catch it.
        let wanted = ["iss_alpha", "iss_beta"];
        let (clause, next) = in_clause_placeholders(wanted.len(), 1);
        assert_eq!(next, wanted.len() + 1, "the next free bind index follows the clause");
        let in_sql = format!("SELECT COUNT(*) FROM sync_log WHERE entity_id IN {clause}");
        let matched: i64 = tx_with!(&mut tx, |e| {
            let mut query = sqlx::query_scalar::<_, i64>(&in_sql);
            for entity_id in wanted {
                query = query.bind(entity_id);
            }
            query.fetch_one(&mut *e).await
        })
        .expect("run the runtime-bound IN query on the open transaction");
        assert_eq!(
            matched, 2,
            "tx_with!'s numbered placeholders must bind to the values in order"
        );

        tx.commit().await.expect("commit the probe rows");

        let committed: i64 = db_fetch_scalar!(
            db,
            i64,
            "SELECT COUNT(*) FROM sync_log WHERE workspace_id = $1",
            WORKSPACE
        )
        .expect("count the probe rows on the pool after the commit");
        assert_eq!(
            committed, 2,
            "everything the macros wrote must survive the commit"
        );
    }
}

// ─── sql_compat ──────────────────────────────────────────────────────────────
//
// Every helper in `crates/trakkt-core/src/sql_compat.rs` returns a different
// string on the two dialects — there is not one that is byte-identical on both,
// so "the arms agree, nothing to run" is never the reason a helper is absent
// here. What each helper's own unit test can assert is the string it returns;
// what it cannot assert is that a database accepts the string, which is the
// only thing that distinguishes a working Postgres arm from a broken one.
//
// So the criterion for a helper appearing below is that production builds SQL
// with it. A helper nothing calls has no arm to keep working: a body here would
// have to invent a query around a fragment, and would then be asserting that
// the test's own SQL runs. The ledger is stated rather than implied, because
// "the sql_compat helpers are covered" and "nine of twenty-one are, and the
// other twelve are dead" are very different claims to leave a reader holding.
//
// Called by production, and executed here on both backends. The figure beside
// each is `sql_compat::<name>(` call sites outside `apps/server/tests`, so it
// includes the crates' own `#[cfg(test)]` modules; it is there to show which
// helpers carry weight, not as an exact production count. What *was* checked
// exactly, one helper at a time, is the split between this list and the next.
// Every name below is called from code that ships — eight from `pub` functions
// (seven services, plus `filter_sql::clauses_to_sql`), and `within_seconds` from
// `activity_service::coalesce_or_insert_activity`, a private helper on the
// activity write path. Every name in the second list
// has no call site at all outside `sql_compat.rs`'s own unit tests and this
// file.
//
//   now                  74 call sites  — this section, and every seed helper
//   bool_true            48             — every_migration_file_is_recorded_as_applied
//   bool_false           20             — via create_notification and the bulk_*
//                                         phases of the notification body below
//   cast_to_json         12             — this section
//   cast_to_date          6             — project_dates_and_archive_stamp_survive_the_round_trip
//   ago_days              2             — sync_log_pruning_selects_by_age_on_both_dialects
//   within_seconds        1             — this section
//   cast_to_timestamptz   1             — project_dates_and_archive_stamp_survive_the_round_trip
//   value_in_json_array   1             — search_filter_clauses_match_the_issue_list_semantics
//
// Not called by production, and therefore not executed here:
//
//   cast_to_text, cast_to_uuid, ilike, coalesce_now, any_in_array, ago_seconds,
//   ago_seconds_param, add_hours, add_days, json_extract_text,
//   full_table_name_expr, full_table_name_expr_prefixed
//
// Three notes on that second list, because "no caller" is a claim worth being
// precise about:
//
// - `cast_to_text` has no production caller because production spells the cast
//   out — `CAST(p.start_date AS TEXT)` in `PROJECT_SELECT` and its siblings.
//   The only caller is this file, which uses it to build the `sync_log` probe
//   SELECT in the tx-macro body, so it does execute on both backends; it is
//   listed here rather than above because nothing ships depending on it.
// - `any_in_array`'s Postgres arm is `$1 = ANY(column)`, which needs a Postgres
//   array column. There is none: every list in this schema is stored as JSON
//   TEXT on both dialects. The arm is not merely uncalled, it is unrunnable
//   against the schema that ships.
// - `full_table_name_expr` and `full_table_name_expr_prefixed` name
//   `project_id`, `dataset_id` and `table_id` in one row. No table in either
//   migration directory has that shape; they are a port from another codebase.
//
// Twelve uncalled helpers is a deletion, not a testing gap, and deleting public
// API is not what this ticket is. TRA-10001 leaves them and says so here.

dual_backend_test! {
    /// `sql_compat::now` and `sql_compat::cast_to_json` produce SQL each
    /// backend accepts, and values each backend reads back.
    ///
    /// Both are string fragments spliced into hand-built SQL, so their unit
    /// tests can only assert what they return, never that the database accepts
    /// it. `now` has to yield a value that compares as a timestamp afterwards —
    /// `NOW()` against TIMESTAMPTZ on Postgres, `datetime('now')` against TEXT
    /// on SQLite — and `cast_to_json` has to make a bound JSON string
    /// assignable to a JSONB column on Postgres while leaving SQLite's TEXT
    /// column alone. These are the two `sync_entry_insert_sql` depends on.
    async fn sql_compat_now_and_cast_to_json_produce_working_sql(db) {
        seed_tenancy(db).await;

        let is_pg = db.is_postgres();
        let now = sql_compat::now(is_pg);
        let data_expr = sql_compat::cast_to_json(is_pg, "$5");

        let payload = serde_json::json!({ "title": "compat", "nested": { "n": 1 } });
        let payload_text = serde_json::to_string(&payload).expect("serialise the probe payload");

        let insert = format!(
            "INSERT INTO sync_log (entity_type, entity_id, workspace_id, action, data, created_at) \
             VALUES ($1, $2, $3, $4, {data_expr}, {now})"
        );
        db_execute!(
            db,
            &insert,
            entity_types::ISSUE,
            "iss_compat",
            WORKSPACE,
            "insert",
            &payload_text
        )
        .expect("insert a row whose timestamp and JSON payload come from sql_compat");

        // `now` produced something the backend treats as a timestamp: the row is
        // findable by a timestamp comparison, not merely non-empty. 120s rather
        // than a tight bound because the only thing being asserted is that the
        // value is a real current timestamp, and a loaded CI runner is allowed
        // to be slow.
        let recent_filter = sql_compat::within_seconds(is_pg, "created_at", 120);
        let recent: i64 = db_fetch_scalar!(
            db,
            i64,
            &format!("SELECT COUNT(*) FROM sync_log WHERE entity_id = $1 AND {recent_filter}"),
            "iss_compat"
        )
        .expect("compare the created_at sql_compat::now wrote against the current time");
        assert_eq!(
            recent, 1,
            "sql_compat::now must write a value the same backend compares as a \
             current timestamp"
        );

        // `cast_to_json` produced a value the column accepts and gives back
        // unchanged. Read through the production delta path, which is what any
        // client actually receives.
        let entries = get_entries_since(db, WORKSPACE, USER, 0, 10)
            .await
            .expect("read the entry back through the production delta path");
        let compat = entries
            .iter()
            .find(|action| action.entity_id == "iss_compat")
            .expect("the inserted entry is in the delta");
        assert_eq!(
            compat.data.as_ref(),
            Some(&payload),
            "sql_compat::cast_to_json must round-trip the payload — on Postgres \
             the bound TEXT has to become JSONB on the way in and TEXT again on \
             the way out"
        );
    }
}

/// The dates `project_dates_and_archive_stamp_survive_the_round_trip` writes.
///
/// `archived_at` carries a zone offset because the Postgres column is
/// `TIMESTAMPTZ`; a bare local time would be resolved against the server's
/// `TimeZone` setting, which is the database's configuration and not something
/// a test should be asserting through.
const PROJECT_START_DATE: &str = "2026-01-15";
const PROJECT_TARGET_DATE: &str = "2026-03-31";
const PROJECT_ARCHIVED_AT: &str = "2026-02-01 09:30:00+00";

dual_backend_test! {
    /// `sql_compat::cast_to_date` and `sql_compat::cast_to_timestamptz` produce
    /// SQL each backend accepts, for a bind that is not NULL.
    ///
    /// Both are already in SQL that runs on both backends today —
    /// `create_project` splices two `cast_to_date`s into its INSERT — but every
    /// existing body reaches them with `start_date: None`, and a NULL bind is
    /// exactly the case that works with or without a cast. `docs/CODING_STANDARDS.md`
    /// records that shape as the reason the JSONB cast bug stayed hidden: "NULL
    /// values happen to work without the cast, masking the bug until real data
    /// is written". So the coverage those bodies provide for these two helpers
    /// is the masked kind, and this is the unmasked one.
    ///
    /// `update_project` is the vehicle for the second half because it is where
    /// all three casts meet the *dynamic* placeholder numbering: the SET clause
    /// is assembled field by field with a running `${param_idx}`, and the binds
    /// are then replayed in the same order through `tx_with!`. SQLite accepts
    /// either numbering, so an off-by-one there is a Postgres-only defect, and
    /// `archived_at` — the last and highest-numbered of the three — is the one
    /// it would land on.
    ///
    /// `archived_at` is asserted by prefix, not equality. It is `TIMESTAMPTZ` on
    /// Postgres, which renders the value in the server's own output format, and
    /// TEXT on SQLite, which hands back the bytes it was given. The date is what
    /// both must agree on; the rendering is not a thing either backend owes the
    /// other.
    async fn project_dates_and_archive_stamp_survive_the_round_trip(db) {
        seed_tenancy(db).await;

        let created = trakkt_auth::project_service::create_project(
            db,
            &trakkt_auth::project_service::CreateProjectParams {
                workspace_id: WORKSPACE,
                name: "Dated",
                description: None,
                icon: None,
                color: None,
                lead_id: None,
                start_date: Some(PROJECT_START_DATE),
                target_date: Some(PROJECT_TARGET_DATE),
            },
            None,
        )
        .await
        .expect("create a project whose dates are bound through cast_to_date");

        // `create_project` re-reads the row on its own transaction and returns
        // what it read, so this is the INSERT's cast and the SELECT's
        // `CAST(... AS TEXT)` both reporting.
        assert_eq!(
            (created.start_date.as_deref(), created.target_date.as_deref()),
            (Some(PROJECT_START_DATE), Some(PROJECT_TARGET_DATE)),
            "a date bound through cast_to_date must come back as the date that \
             went in — on Postgres the TEXT bind has to become a DATE on the way \
             in and TEXT again on the way out"
        );

        let updated = trakkt_auth::project_service::update_project(
            db,
            &trakkt_auth::project_service::UpdateProjectParams {
                project_id: &created.project_id,
                name: None,
                description: None,
                icon: None,
                color: None,
                status: None,
                lead_id: None,
                start_date: Some(Some(PROJECT_TARGET_DATE)),
                target_date: Some(Some(PROJECT_START_DATE)),
                archived_at: Some(Some(PROJECT_ARCHIVED_AT)),
            },
            None,
        )
        .await
        .expect("update the two dates and the archive stamp in one statement");

        // Swapped deliberately: an update that bound the two dates in the wrong
        // order would be invisible if both were set to the same value.
        assert_eq!(
            (updated.start_date.as_deref(), updated.target_date.as_deref()),
            (Some(PROJECT_TARGET_DATE), Some(PROJECT_START_DATE)),
            "each date must be written to the column its placeholder names. The \
             SET clause is numbered at runtime and the binds are replayed \
             separately, so a numbering that slipped puts each value in the \
             other's column"
        );

        let archived_at = updated
            .archived_at
            .as_deref()
            .expect("the archive stamp bound through cast_to_timestamptz must be stored");
        assert!(
            archived_at.starts_with("2026-02-01"),
            "archived_at must round-trip to the instant it was given; got \
             {archived_at:?}"
        );

        // Read back off the pool rather than trusting the value the service
        // returned from inside its own transaction: `cast_to_timestamptz` has to
        // survive the commit, and this is also the read every client makes.
        let listed = trakkt_auth::project_service::list_projects(db, WORKSPACE)
            .await
            .expect("list the workspace's projects after the update");
        let listed = listed
            .iter()
            .find(|project| project.project_id == created.project_id)
            .expect("the updated project is in the workspace's list");
        assert_eq!(
            (listed.start_date.as_deref(), listed.target_date.as_deref()),
            (Some(PROJECT_TARGET_DATE), Some(PROJECT_START_DATE)),
            "the committed dates must match what the update reported"
        );
        assert_eq!(
            listed.archived_at.as_deref(),
            Some(archived_at),
            "the committed archive stamp must match what the update reported"
        );

        // The clear arm: `Some(None)` sets the column to NULL, which is the path
        // where the cast is applied to a NULL bind. It has to keep working, or
        // unarchiving fails on Postgres alone.
        let unarchived = trakkt_auth::project_service::update_project(
            db,
            &trakkt_auth::project_service::UpdateProjectParams {
                project_id: &created.project_id,
                name: None,
                description: None,
                icon: None,
                color: None,
                status: None,
                lead_id: None,
                start_date: None,
                target_date: None,
                archived_at: Some(None),
            },
            None,
        )
        .await
        .expect("unarchive the project by binding NULL through cast_to_timestamptz");
        assert_eq!(
            unarchived.archived_at, None,
            "Some(None) must clear archived_at rather than leaving the stamp"
        );
    }
}

/// A `created_at` value `days` in the past, as SQL literal text for this
/// backend.
///
/// Deliberately not built from `sql_compat`. The helper under test is
/// `sql_compat::ago_days`, and backdating the fixture with it would make the
/// body assert only that the fragment agrees with itself.
///
/// Nor is there another helper to reach for. `sql_compat::add_days` is the
/// nearest — it yields a shifted timestamp rather than a comparison — but it
/// cannot express a *negative* shift on SQLite: `add_days(false, "datetime('now')", -90)`
/// produces `datetime(datetime('now'), '+-90 days')`, and SQLite returns NULL
/// for that modifier rather than a date. It also has no production caller.
/// Writing a new helper for one fixture would be adding production API to serve
/// a test.
fn days_ago_literal(is_pg: bool, days: i64) -> String {
    if is_pg {
        format!("NOW() - INTERVAL '{days} days'")
    } else {
        format!("datetime('now', '-{days} days')")
    }
}

dual_backend_test! {
    /// `sql_compat::ago_days` selects the rows that are old enough, on a bind
    /// each backend accepts.
    ///
    /// This is the helper that was broken on Postgres. `make_interval`'s `days`
    /// argument is `integer`; both callers bind an `i64`, which sqlx sends as
    /// `INT8`; and `bigint -> integer` is an assignment cast in Postgres, not an
    /// implicit one. Named-notation resolution therefore found no candidate and
    /// every call failed with `function make_interval(days => bigint) does not
    /// exist`, while the whole workspace's SQLite tests passed over it, because
    /// SQLite concatenates the bind into a string modifier and never sees a
    /// width at all. TRA-10001 added the `::int` cast; this is what holds it
    /// there.
    ///
    /// The two callers are in very different states, and the difference is worth
    /// stating precisely rather than rounding up:
    ///
    /// - `archive_service::run_archive_sweep` ships and runs. `apps/server/src/main.rs`
    ///   spawns it on an hourly interval at startup, and it reaches this helper
    ///   with `i64::from(archive_days)`. It gets there only for a team that has
    ///   an archive window configured — `get_team_archive_days` returning `None`
    ///   is a `continue` before the query is built — so the claim that holds
    ///   without knowing production's team settings is that on Postgres this
    ///   sweep has never archived an issue. Either some team has a window set,
    ///   and the first one reached propagates the error with `?` and aborts the
    ///   whole run; or none has, and the query is never built and nothing is
    ///   eligible anyway. Neither reaches a user: the first is warned as
    ///   `Archive sweep failed` and the loop waits for the next hour, and the
    ///   second returns `Ok(0)`, which the caller logs nothing for.
    /// - `sync_log_service::prune_old_entries` has never run in production at
    ///   all. It is `pub`, fully implemented, and called from nowhere — no
    ///   scheduler, no server function, no CLI subcommand. It cannot have failed
    ///   in production because it has never executed there, and its `sync_log`
    ///   rows have never been pruned for the same reason. That is TRA-10027,
    ///   which is open and is where the missing call site belongs; nothing here
    ///   fixes it or should be read as having fixed it.
    ///
    /// So the body drives `prune_old_entries` even though it is the caller that
    /// does not ship, because it is the one reachable from a test: the sweep
    /// takes a `&WebSocketManager` rather than an `Option`. The fragment is the
    /// same one in both — same helper, same `i64` — so executing it here is what
    /// covers the sweep's arm, and driving the sweep as well would add a second
    /// execution of one fragment rather than a second fragment.
    async fn sync_log_pruning_selects_by_age_on_both_dialects(db) {
        seed_tenancy(db).await;

        let is_pg = db.is_postgres();
        let now = sql_compat::now(is_pg);

        let insert = format!(
            "INSERT INTO sync_log (entity_type, entity_id, workspace_id, action, created_at) \
             VALUES ($1, $2, $3, 'insert', {now})"
        );
        db_execute!(db, &insert, entity_types::ISSUE, "iss_recent", WORKSPACE)
            .expect("insert the entry that is inside the retention window");

        let backdated = format!(
            "INSERT INTO sync_log (entity_type, entity_id, workspace_id, action, created_at) \
             VALUES ($1, $2, $3, 'insert', {})",
            days_ago_literal(is_pg, 90)
        );
        db_execute!(db, &backdated, entity_types::ISSUE, "iss_ancient", WORKSPACE)
            .expect("insert the entry that is outside the retention window");

        // The premise: both rows are there before the prune, so a prune that
        // deleted nothing and a fixture that inserted nothing are told apart.
        assert_eq!(
            surviving_sync_entity_ids(db).await,
            vec!["iss_ancient".to_string(), "iss_recent".to_string()],
            "both probe entries must exist before the prune, or the assertion \
             after it proves nothing"
        );

        let pruned = trakkt_auth::sync_log_service::prune_old_entries(db, 30)
            .await
            .expect("prune the entries older than the 30-day retention window");

        assert_eq!(
            pruned, 1,
            "exactly the one backdated entry is older than 30 days, so the prune \
             must report removing one row"
        );
        assert_eq!(
            surviving_sync_entity_ids(db).await,
            vec!["iss_recent".to_string()],
            "the prune must keep the entry inside the window and drop the one \
             outside it. Keeping both means the age predicate matched nothing; \
             dropping both means it matched everything, and a client's delta \
             cursor would point past entries it never received."
        );
    }
}

/// Every `sync_log` entity id still present, ordered so assertions can compare
/// directly.
async fn surviving_sync_entity_ids(db: &DbPool) -> Vec<String> {
    #[derive(sqlx::FromRow)]
    struct Row {
        entity_id: String,
    }
    db_fetch_all!(db, Row, "SELECT entity_id FROM sync_log ORDER BY entity_id")
        .expect("read the sync entries left after the prune")
        .into_iter()
        .map(|row| row.entity_id)
        .collect()
}

// ─── sort_order: the column width the row type declares ──────────────────────
//
// The defect this suite was built in response to, and the one it could not yet
// have caught. `apps/server/migrations/20260509000003_projects.sql` declared
// `sort_order real` — FLOAT4 — while `project_service::ProjectRow` declares it
// `f64`. sqlx refuses that decode rather than widening it, so every read of the
// projects table failed on Postgres and passed on SQLite, whose REAL is 8-byte
// unconditionally.
//
// It shipped twice. TRA-216 (c607bb5, 31 May 2026) papered over it with
// `CAST(p.sort_order AS DOUBLE PRECISION)` in `PROJECT_SELECT` after the
// projects list page was found blocked on fresh Postgres databases; TRA-9906
// (1926e08, 10 June 2026) migrated the column to DOUBLE PRECISION and took the
// cast back out, which is the state the assertions below hold.
//
// # Which read path this covers, and why it is one and not two
//
// The ticket asks for the projects list, MCP `list_projects`, or both. There is
// one decode: `PROJECT_SELECT` and `ProjectRow`, in `trakkt_auth::project_service`.
// `trakkt_api::projects::list_projects` — the handler MCP and the REST route
// share — is `project_service::list_projects` followed by `serde_json::to_value`,
// and the Leptos projects list page reaches the same function through the same
// handler. The two places the bug was seen were two presentations of one query,
// which is why fixing the SELECT in TRA-216 fixed both at once.
//
// So the body below asserts against `project_service::list_projects`, where the
// decode is, and then again through `trakkt_api::projects::list_projects`. The
// second is not a second decode; it is there so that giving the API surface a
// query of its own has to be done in front of an assertion rather than behind
// one.

/// Two `sort_order` values that are distinct in `f64` and identical in `f32`.
///
/// `2^-24` is half a step at 1.0 in `f32`, so `1.0 + 2^-24` rounds to exactly
/// 1.0 there under round-half-to-even, while `f64` keeps all 24 bits of it with
/// 28 to spare. Ordinary values like 1.0 and 2.0 would survive a FLOAT4 column
/// unchanged, and would make the value assertions below pass against precisely
/// the storage that caused the outage — so the pair is chosen to be one a
/// 4-byte column cannot keep apart.
///
/// This is not a contrived precision: the board reorders by fractional
/// indexing, taking the midpoint of two neighbours (`crates/trakkt-ui/src/pages/board.rs`),
/// and repeated bisection between two adjacent cards reaches gaps this size
/// after about two dozen drags. Collapsing them makes the order the database
/// returns depend on `created_at` instead, which is to say it stops being the
/// order the user dragged.
/// Written as half an `f32` epsilon rather than as a decimal literal, so the
/// property the pair is chosen for is the expression rather than a comment
/// beside it: `f32::EPSILON` *is* the step between representable `f32`s at 1.0,
/// so half of it is by construction the largest offset `f32` must round away
/// and `f64` keeps exactly.
const ADJACENT_SORT_ORDER: [f64; 2] = [1.0, 1.0 + (f32::EPSILON as f64) / 2.0];

/// Give `project_id` an explicit `sort_order`.
///
/// Written with a statement rather than through a service because no service
/// writes this column: `create_project` inserts a literal `0` and
/// `update_project` has no `sort_order` field. That is worth knowing and does
/// not weaken the body — the defect was in the *read*, which every projects
/// query performs, and which the assertions below make through the real
/// service functions.
async fn set_project_sort_order(db: &DbPool, project_id: &str, sort_order: f64) {
    db_execute!(
        db,
        "UPDATE projects SET sort_order = $1 WHERE project_id = $2",
        sort_order,
        project_id
    )
    .unwrap_or_else(|e| panic!("set the sort_order of project {project_id}: {e}"));
}

dual_backend_test! {
    /// `projects.sort_order` decodes into the `f64` its row type declares, at
    /// full width.
    ///
    /// Two assertions, and each rules out a different wrong state. That the
    /// reads *succeed* is the FLOAT4 decode itself: sqlx will not widen a
    /// 4-byte column into `f64`, it errors, and the projects list page returns
    /// nothing at all. That the two values come back *distinct and in order* is
    /// the narrowing: a column, cast or row type that is 4 bytes anywhere along
    /// the path stores both [`ADJACENT_SORT_ORDER`] values as 1.0, and every
    /// read still succeeds while the ordering the numbers existed to express is
    /// gone. A test that only checked the call returned `Ok` would pass against
    /// that.
    ///
    /// Both assertions are made through `list_projects`, `get_project_in_workspace`
    /// and the shared API handler, because `PROJECT_SELECT` is spliced into all
    /// three and a `WHERE` clause is not what decides how a column decodes.
    async fn project_sort_order_decodes_at_the_width_its_row_type_declares(db) {
        seed_tenancy(db).await;

        // Created in the opposite order to the one they must come back in, so
        // the ORDER BY is doing the work rather than the insertion order.
        let second = trakkt_auth::project_service::create_project(
            db,
            &trakkt_auth::project_service::CreateProjectParams {
                workspace_id: WORKSPACE,
                name: "Second by sort order",
                description: None,
                icon: None,
                color: None,
                lead_id: None,
                start_date: None,
                target_date: None,
            },
            None,
        )
        .await
        .expect("create the project that sorts second");

        let first = trakkt_auth::project_service::create_project(
            db,
            &trakkt_auth::project_service::CreateProjectParams {
                workspace_id: WORKSPACE,
                name: "First by sort order",
                description: None,
                icon: None,
                color: None,
                lead_id: None,
                start_date: None,
                target_date: None,
            },
            None,
        )
        .await
        .expect("create the project that sorts first");

        set_project_sort_order(db, &first.project_id, ADJACENT_SORT_ORDER[0]).await;
        set_project_sort_order(db, &second.project_id, ADJACENT_SORT_ORDER[1]).await;

        let listed = trakkt_auth::project_service::list_projects(db, WORKSPACE)
            .await
            .expect(
                "list the workspace's projects — this is the read that failed on \
                 every Postgres database while sort_order was FLOAT4",
            );

        assert_eq!(
            listed.iter().map(|p| p.project_id.as_str()).collect::<Vec<_>>(),
            vec![first.project_id.as_str(), second.project_id.as_str()],
            "the projects must come back in sort_order, and the two orders \
             differ by less than a FLOAT4 can represent — a 4-byte column stores \
             both as 1.0 and the tie falls to created_at, which is the reverse \
             of this"
        );
        assert_eq!(
            listed.iter().map(|p| p.sort_order).collect::<Vec<_>>(),
            ADJACENT_SORT_ORDER.to_vec(),
            "each sort_order must come back bit-for-bit as it was written. \
             Anything 4 bytes wide on the path — the column, a CAST, or the row \
             type — collapses both of these to 1.0 while every read still \
             succeeds"
        );

        // The single-row query. Same SELECT, different WHERE; asserted so that
        // a future divergence between the list and detail reads cannot take the
        // decode with it.
        let fetched = trakkt_auth::project_service::get_project_in_workspace(
            db,
            &second.project_id,
            WORKSPACE,
        )
        .await
        .expect("read the second project on its own");
        assert_eq!(
            fetched.sort_order, ADJACENT_SORT_ORDER[1],
            "the single-project read decodes sort_order through the same row \
             type and must agree with the list"
        );

        // The API surface MCP `list_projects` and the REST route both call. It
        // delegates to `project_service::list_projects` and serialises, so this
        // is not a second decode — it is the assertion that has to be moved,
        // rather than quietly bypassed, if it ever becomes one.
        let ctx = trakkt_api::ApiCtx::from_leptos(
            WORKSPACE.to_owned(),
            USER.to_owned(),
            db,
            None,
            None,
            None,
            "http://localhost:3100",
        );
        let payload = trakkt_api::projects::list_projects(
            &ctx,
            trakkt_types::api::ListProjectsApiParams {},
        )
        .await
        .expect("list the projects through the handler MCP and the REST route share");

        let orders: Vec<f64> = payload
            .as_array()
            .expect("the handler returns a JSON array of projects")
            .iter()
            .map(|project| {
                project
                    .get("sort_order")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or_else(|| panic!("a project in the handler's output has no numeric sort_order: {project}"))
            })
            .collect();
        assert_eq!(
            orders,
            ADJACENT_SORT_ORDER.to_vec(),
            "the API surface must carry the same orders, in the same sequence, \
             as the service it delegates to"
        );
    }
}

dual_backend_test! {
    /// The rest of the `sort_order` family decodes at the width its row type
    /// declares too.
    ///
    /// Four more columns carry this name, and they do not all have the same
    /// type: `project_milestones.sort_order` is `integer`/`INTEGER` read into
    /// `i32`, while `issues`, `views` and `favorites` are DOUBLE PRECISION/REAL
    /// read into `f64` — `issues` nullably, which is a decode of its own.
    ///
    /// They are asserted together because what shipped twice was not a mistake
    /// about `projects` in particular. It was one column in a family of five
    /// declared a width narrower than the rest, in a schema where the other
    /// dialect makes every float 8 bytes and cannot report the difference. The
    /// question worth keeping answered is whether the family still agrees, and
    /// the only body that keeps answering it is one that reads all of them.
    ///
    /// Each read goes through the real list service, because that is what
    /// decides the row type, and each value is checked as well as each call —
    /// see `project_sort_order_decodes_at_the_width_its_row_type_declares` for
    /// why `Ok` alone is not enough.
    async fn every_sort_order_column_decodes_at_the_width_its_row_type_declares(db) {
        seed_tenancy(db).await;

        // ── issues: DOUBLE PRECISION / REAL into Option<f64> ──
        //
        // One of the two columns in the family a service writes a non-default
        // value into — `views` below is the other, and `projects`,
        // `project_milestones` and `favorites` all have a literal `0` in their
        // INSERT and no update path that touches the column. Here the board's
        // drag handler calls `update_issue` with a fractional index, so these
        // are the values a real reorder produces.
        let ordered = create_issue(db, "Dragged into place").await;
        let unordered = create_issue(db, "Never dragged").await;

        trakkt_auth::issue_service::update_issue(
            db,
            WORKSPACE,
            TEAM_KEY,
            ordered.number,
            &IssueUpdate {
                sort_order: Some(Some(ADJACENT_SORT_ORDER[1])),
                ..Default::default()
            },
            Some(USER),
            ActionSource::User,
            None,
            None,
        )
        .await
        .expect("give the issue the sort_order a board drag would write");

        let issues = trakkt_auth::issue_service::list_issues(
            db,
            WORKSPACE,
            Some(TEAM),
            &trakkt_types::models::IssueFilters::default(),
        )
        .await
        .expect("list the team's issues");

        let issue_order = |issue_id: &str| {
            issues
                .iter()
                .find(|issue| issue.issue_id == issue_id)
                .unwrap_or_else(|| panic!("issue {issue_id} is missing from the list"))
                .sort_order
        };
        assert_eq!(
            issue_order(&ordered.issue_id),
            Some(ADJACENT_SORT_ORDER[1]),
            "issues.sort_order must decode at full width — the board's fractional \
             indexing writes gaps this size, and a narrower decode either fails \
             the read or loses the position"
        );
        assert_eq!(
            issue_order(&unordered.issue_id), None,
            "an issue that was never dragged has a NULL sort_order, and the \
             nullable decode has to hold as well as the value one. Without this \
             the assertion above would be satisfied by a row type that could not \
             decode NULL at all"
        );

        // ── project_milestones: integer / INTEGER into i32 ──
        //
        // The odd one out of the family, and the reason this body reads more
        // than the floats: a width mistake here would be an integer one, which
        // no assertion about f64 can see.
        let project = trakkt_auth::project_service::create_project(
            db,
            &trakkt_auth::project_service::CreateProjectParams {
                workspace_id: WORKSPACE,
                name: "Holds a milestone",
                description: None,
                icon: None,
                color: None,
                lead_id: None,
                start_date: None,
                target_date: None,
            },
            None,
        )
        .await
        .expect("create the project the milestone hangs off");

        let milestone = trakkt_auth::project_service::create_milestone(
            db,
            &project.project_id,
            "Beta",
            None,
            None,
            None,
            WORKSPACE,
        )
        .await
        .expect("create the milestone whose sort_order is read back below");

        // `create_milestone` inserts a literal 0, as `create_project` does, so
        // the value is set here to something an all-zeroes read cannot match.
        db_execute!(
            db,
            "UPDATE project_milestones SET sort_order = $1 WHERE milestone_id = $2",
            7_i32,
            &milestone.milestone_id
        )
        .expect("give the milestone a sort_order no default would produce");

        let milestones = trakkt_auth::project_service::list_milestones(db, &project.project_id)
            .await
            .expect("list the project's milestones");
        assert_eq!(
            milestones.iter().map(|m| m.sort_order).collect::<Vec<_>>(),
            vec![7_i32],
            "project_milestones.sort_order is an integer column read into i32, \
             and must decode as one"
        );

        // ── views and favorites: DOUBLE PRECISION / REAL into f64 ──
        //
        // Structurally the same decode as `projects`, which is the point: these
        // are the columns `projects` was supposed to match and did not. A pair
        // of adjacent orders again, so a narrowing anywhere is visible rather
        // than absorbed by a round number.
        let view = trakkt_auth::view_service::create_view(
            db,
            &trakkt_auth::view_service::CreateViewParams {
                workspace_id: WORKSPACE,
                user_id: USER,
                name: "Ordered view",
                icon: None,
                filters: "{}",
                display_options: "{}",
                is_shared: false,
                team_id: None,
                position: 0,
            },
            None,
        )
        .await
        .expect("create the view whose sort_order is read back below");

        trakkt_auth::view_service::update_view(
            db,
            &trakkt_auth::view_service::UpdateViewParams {
                view_id: &view.view_id,
                name: None,
                icon: None,
                filters: None,
                display_options: None,
                is_shared: None,
                sort_order: Some(ADJACENT_SORT_ORDER[1]),
                team_id: None,
                position: None,
            },
            None,
        )
        .await
        .expect("set the view's sort_order through the service that owns it");

        let views = trakkt_auth::view_service::list_views(db, WORKSPACE, USER, None)
            .await
            .expect("list the user's views");
        assert_eq!(
            views.iter().map(|v| v.sort_order).collect::<Vec<_>>(),
            vec![ADJACENT_SORT_ORDER[1]],
            "views.sort_order must decode at full width, like every other \
             DOUBLE PRECISION column in this family"
        );

        let favorite = trakkt_auth::favorite_service::add_favorite(
            db,
            USER,
            WORKSPACE,
            FavoriteTarget::Project,
            &project.project_id,
            None,
        )
        .await
        .expect("pin the project so there is a favorite row to read");

        // `add_favorite` inserts a literal 0 like the other two writers, so the
        // value comes from a statement here for the same reason.
        db_execute!(
            db,
            "UPDATE favorites SET sort_order = $1 WHERE favorite_id = $2",
            ADJACENT_SORT_ORDER[1],
            &favorite.favorite_id
        )
        .expect("give the favorite a sort_order no default would produce");

        let favorites = trakkt_auth::favorite_service::list_favorites(db, USER, WORKSPACE)
            .await
            .expect("list the user's favorites");
        assert_eq!(
            favorites.iter().map(|f| f.sort_order).collect::<Vec<_>>(),
            vec![ADJACENT_SORT_ORDER[1]],
            "favorites.sort_order must decode at full width, like every other \
             DOUBLE PRECISION column in this family"
        );
    }
}

// ─── get_entries_since: the TEAM membership predicate ────────────────────────

/// The second user the TEAM visibility body needs, enrolled in `WORKSPACE`.
///
/// `seed_workspace` enrols only the owner, and `WebSocketManager` and the delta
/// read both key off `workspace_users` — so a user without this row is not a
/// member of the workspace at all, and "a workspace member who is not a team
/// member" is exactly the case under test.
async fn seed_second_workspace_member(db: &DbPool, user_id: &str) {
    seed_user(db, user_id, &format!("{user_id}@example.test"))
        .await
        .expect("seed the workspace member who joins no team");

    let now = sql_compat::now(db.is_postgres());
    let bool_true = sql_compat::bool_true(db.is_postgres());
    db_execute!(
        db,
        &format!(
            "INSERT INTO workspace_users (workspace_id, user_id, role, active, created_at) \
             VALUES ($1, $2, 'member', {bool_true}, {now})"
        ),
        WORKSPACE,
        user_id
    )
    .expect("enrol the second user in the workspace");
}

/// Every TEAM entry `user_id` receives from a delta-from-zero, as
/// `(entity_id, action)`.
async fn team_delta(db: &DbPool, user_id: &str) -> Vec<(String, SyncActionType)> {
    get_entries_since(db, WORKSPACE, user_id, 0, 10_000)
        .await
        .expect("read the delta stream a reconnecting client would be sent")
        .into_iter()
        .filter(|action| action.entity_type == entity_types::TEAM)
        .map(|action| (action.entity_id, action.action))
        .collect()
}

dual_backend_test! {
    /// TEAM rows that add or refresh a team reach only that team's current
    /// members; TEAM rows that remove one reach everybody.
    ///
    /// TRA-10013 put a correlated `EXISTS` over `team_members`, and a comparison
    /// against string literals for `entity_type` and `action`, into
    /// `get_entries_since` — the query every delta runs. That is new SQL on a hot
    /// path, and the two engines do not have to agree about it: Postgres decides
    /// `VARCHAR(50) <> 'team'` under its own type resolution and may plan the
    /// `EXISTS` as a subplan or a semi-join, while SQLite compares TEXT with its
    /// own affinity rules. A filter that silently matched nothing on one backend
    /// would pass every SQLite test in the workspace and ship as a disclosure, so
    /// the assertion is made against both.
    ///
    /// Driven through the real `team_service` rather than hand-written
    /// `sync_log` rows: what is being checked is which rows the product's own
    /// writers produce and how this query then treats them.
    async fn team_delta_entries_are_scoped_to_current_members(db) {
        const OUTSIDER: &str = "usr_dialect_outsider";

        seed_tenancy(db).await;
        seed_second_workspace_member(db, OUTSIDER).await;

        let team = trakkt_auth::team_service::create_team(
            db,
            &trakkt_auth::team_service::CreateTeamParams {
                workspace_id: WORKSPACE,
                name: "Members Only",
                key: "MEM",
                description: None,
                icon: None,
                creator_id: Some(USER),
            },
            None,
        )
        .await
        .expect("create the team the outsider is not a member of");

        trakkt_auth::team_service::update_team(
            db,
            &team.team_id,
            WORKSPACE,
            Some("Members Only, Renamed".to_owned()),
            None,
            None,
        )
        .await
        .expect("rename the team");

        assert_eq!(
            team_delta(db, OUTSIDER).await,
            Vec::new(),
            "a workspace member who is not a team member must receive no TEAM \
             row for it — not the create, and not the rename"
        );
        assert_eq!(
            team_delta(db, USER).await,
            vec![
                (team.team_id.clone(), SyncActionType::Insert),
                (team.team_id.clone(), SyncActionType::Update),
                (team.team_id.clone(), SyncActionType::Update),
            ],
            "the member must still receive the create, the creator's member-add \
             update and the rename"
        );

        // The delete is written after `DELETE FROM teams`, and `team_members`
        // cascades from `teams(team_id)` on both backends — so by the time this
        // row is read there is no membership left to authorise it. It has to
        // reach the member anyway, or the deleted team stays in their cache.
        trakkt_auth::team_service::delete_team(db, &team.team_id, WORKSPACE, None, None, None)
            .await
            .expect("delete the team");

        assert_eq!(
            team_delta(db, USER).await.last(),
            Some(&(team.team_id.clone(), SyncActionType::Delete)),
            "the member's stream must end with the delete even though their \
             team_members row cascaded away with the team"
        );

        let memberships: i64 = db_fetch_scalar!(
            db,
            i64,
            "SELECT COUNT(*) FROM team_members WHERE team_id = $1",
            &team.team_id
        )
        .expect("count the memberships left after the cascade");
        assert_eq!(
            memberships, 0,
            "the assertion above is only about the cascade if the cascade really \
             happened on this backend"
        );
    }
}

// ─── sync_log ids are issued in commit order ─────────────────────────────────
//
// `sync_id` is a BIGSERIAL, so Postgres hands it out when the row is inserted,
// not when the transaction commits. Two transactions that overlap can therefore
// commit in the opposite order to their ids. A delta client that reads in
// between sees the higher id, moves its cursor past the lower one, and never
// asks for it again: the entity change it describes is lost to that client
// until its cache is wiped. SQLite cannot show this — its pool is pinned to one
// connection, so transactions cannot overlap — which is why these are
// Postgres-only.
//
// This is not exotic. An agent that issues a hundred tool calls in one
// iteration produces exactly this: a hundred overlapping issue updates.

/// Read what a delta client reads: everything above `cursor`, and the cursor it
/// then holds — the last id delivered, as `drain_delta` advances it.
async fn delta_read(db: &DbPool, cursor: i64) -> (Vec<i64>, i64) {
    let entries = get_entries_since(db, WORKSPACE, USER, cursor, 100_000)
        .await
        .expect("read the sync entries above the cursor");
    let ids: Vec<i64> = entries.iter().map(|entry| entry.sync_id).collect();
    let next = ids.last().copied().unwrap_or(cursor);
    (ids, next)
}

/// A takes the lower id and is still open when B, which started later, commits.
/// A delta read in that window must not hand the client a cursor that steps
/// over A's entry.
#[tokio::test]
#[ignore = "requires a live Postgres — see crates/trakkt-core/src/test_helpers/dual_backend.rs"]
async fn a_delta_client_never_skips_an_entry_that_commits_after_a_higher_id() {
    on_postgres(|db| async move {
        seed_tenancy(&db).await;

        let mut tx_a = db.begin().await.expect("open transaction A");
        let id_a = write_sync_entry_in_tx(
            &mut tx_a,
            entity_types::ISSUE,
            "iss_a",
            WORKSPACE,
            SyncAudience::Workspace,
            SyncActionType::Update,
            Some(serde_json::json!({ "title": "a" })),
        )
        .await
        .expect("write A's entry, leaving A open");

        let db_b = db.clone();
        let task_b = tokio::spawn(async move {
            let mut tx_b = db_b.begin().await.expect("open transaction B");
            let id_b = write_sync_entry_in_tx(
                &mut tx_b,
                entity_types::ISSUE,
                "iss_b",
                WORKSPACE,
                SyncAudience::Workspace,
                SyncActionType::Update,
                Some(serde_json::json!({ "title": "b" })),
            )
            .await
            .expect("write B's entry");
            tx_b.commit().await.expect("commit B");
            id_b
        });

        // Long enough for B to commit if nothing stops it, or to park behind A
        // if something does. Either is a legitimate design; what is asserted
        // below is only what the client ends up holding.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        let (seen_before_a_commits, cursor) = delta_read(&db, 0).await;

        tx_a.commit().await.expect("commit A");
        let id_b = task_b.await.expect("B's task completes");
        assert!(id_a < id_b, "A was opened first, so it holds the lower id");

        let (seen_after, _) = delta_read(&db, cursor).await;
        let seen: BTreeSet<i64> = seen_before_a_commits
            .into_iter()
            .chain(seen_after)
            .collect();

        assert_eq!(
            seen,
            BTreeSet::from([id_a, id_b]),
            "a client that synced while A was still open must still receive A's \
             entry on its next delta. It was handed B (id {id_b}) first, so its \
             cursor moved past A (id {id_a}) and A's change never reaches it"
        );
    })
    .await;
}

/// The same hazard at the scale it occurs at: a hundred concurrent writers,
/// each holding its transaction open a little after writing its entry, with a
/// client polling delta throughout. Every committed entry must reach it.
#[tokio::test]
#[ignore = "requires a live Postgres — see crates/trakkt-core/src/test_helpers/dual_backend.rs"]
async fn a_hundred_concurrent_writers_are_all_delivered_to_a_polling_delta_client() {
    on_postgres(|db| async move {
        seed_tenancy(&db).await;

        let writers: Vec<_> = (0..100u64)
            .map(|i| {
                let db = db.clone();
                tokio::spawn(async move {
                    let mut tx = db.begin().await.expect("open a writer transaction");
                    let id = write_sync_entry_in_tx(
                        &mut tx,
                        entity_types::ISSUE,
                        &format!("iss_{i}"),
                        WORKSPACE,
                        SyncAudience::Workspace,
                        SyncActionType::Update,
                        Some(serde_json::json!({ "n": i })),
                    )
                    .await
                    .expect("write the writer's entry");
                    // The rest of a real mutation: activity rows, a notification
                    // fan-out, the commit round trip. Varied so commit order
                    // does not happen to follow id order.
                    tokio::time::sleep(std::time::Duration::from_millis((i * 7919) % 25)).await;
                    tx.commit().await.expect("commit the writer's transaction");
                    id
                })
            })
            .collect();

        let mut cursor = 0;
        let mut seen: BTreeSet<i64> = BTreeSet::new();
        while !writers.iter().all(|writer| writer.is_finished()) {
            let (ids, next) = delta_read(&db, cursor).await;
            seen.extend(ids);
            cursor = next;
            tokio::time::sleep(std::time::Duration::from_millis(3)).await;
        }
        let (ids, _) = delta_read(&db, cursor).await;
        seen.extend(ids);

        let mut committed: BTreeSet<i64> = BTreeSet::new();
        for writer in writers {
            committed.insert(writer.await.expect("a writer task completes"));
        }

        let lost: Vec<i64> = committed.difference(&seen).copied().collect();
        assert!(
            lost.is_empty(),
            "{} of {} committed sync entries never reached the delta client: {lost:?}",
            lost.len(),
            committed.len()
        );
    })
    .await;
}

// ─── The harness itself ──────────────────────────────────────────────────────

/// A failing Postgres body still drops its throwaway database, and still fails.
///
/// `on_postgres` catches the body's panic so teardown runs, then re-raises it.
/// Both halves of that need proving: a catch that swallowed the panic would turn
/// every failing Postgres test green, and a teardown that never ran would leave
/// a `trakkt_test_*` database behind for every failure. Asserting them means
/// deliberately failing a body, which no `dual_backend_test!` can express — so
/// this one is written out, and is Postgres-only because the SQLite half has no
/// database to leak.
///
/// `#[ignore]`d on the same terms as every Postgres half here.
#[tokio::test]
#[ignore = "requires a live Postgres — see crates/trakkt-core/src/test_helpers/dual_backend.rs"]
async fn a_panicking_postgres_body_still_drops_its_database_and_still_fails() {
    const MESSAGE: &str = "deliberate failure inside a dual-backend Postgres body";

    let recorded: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&recorded);

    let outcome = AssertUnwindSafe(on_postgres(move |db| async move {
        let name: String = db_fetch_scalar!(&db, String, "SELECT current_database()")
            .expect("read the name of the throwaway database the body is running in");
        *captured
            .lock()
            .expect("record the throwaway database name for the assertions below") = Some(name);
        panic!("{MESSAGE}");
    }))
    .catch_unwind()
    .await;

    // Checked before the recorded name, deliberately: when `on_postgres` fails
    // to reach Postgres at all it panics before the body runs, and asserting on
    // the name first would report "the body never ran" while hiding the panic
    // that says why. This way the connection failure is what the assertion
    // prints.
    let panic = outcome.expect_err(
        "on_postgres must re-raise the body's panic — a swallowed panic reports \
         every failing Postgres test as a pass",
    );
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .expect("the panic payload is the formatted String the body raised");
    assert_eq!(
        message, MESSAGE,
        "the payload must be passed through untouched so libtest reports the \
         original assertion message and location"
    );

    let name = recorded
        .lock()
        .expect("read back the recorded throwaway database name")
        .clone()
        .expect("the body ran far enough to record its database name");

    assert!(
        !database_exists(&name).await,
        "{name} must be dropped even though the body panicked — otherwise every \
         failing Postgres test leaves a database behind"
    );
}

// ─── Schema parity between the dialects ──────────────────────────────────────
//
// TRA-9999. Everything above executes a query on both backends; this section
// compares the two *schemas* the queries run against. It exists because the
// drift it now guards had accumulated invisibly for months: measured on the
// migrated schemas, Postgres declared 78 foreign keys and SQLite 66. Twelve
// existed only on Postgres, four more differed in ON DELETE, and three TEXT
// primary keys were nullable on SQLite alone.
//
// The four differing-ON-DELETE keys were the dangerous ones. All four cascaded
// on Postgres and were NO ACTION on SQLite, so deleting the parent succeeded in
// production and was rejected outright on SQLite — a change ships green through
// CI and breaks on one backend. TRA-9989 was that shape and made an issue
// undeletable in production.
//
// The two checks below compare live schemas rather than a table of expected
// constraints written out here. A hand-maintained table would answer "does the
// schema match what someone once wrote down", which decays; comparing the two
// migrated schemas to each other answers "do the dialects still agree", needs
// no edit when a migration adds a constraint to both, and fails the moment one
// adds it to only one.

/// One foreign key, reduced to the form both dialects can be read into.
///
/// Deliberately no constraint name: Postgres names its keys
/// (`api_tokens_user_id_fkey`) and SQLite numbers them per table, so the names
/// can never match and comparing them would report drift on every row.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ForeignKey {
    table: String,
    columns: String,
    references_table: String,
    references_columns: String,
    on_delete: String,
}

impl std::fmt::Display for ForeignKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}({}) -> {}({}) ON DELETE {}",
            self.table, self.columns, self.references_table, self.references_columns,
            self.on_delete
        )
    }
}

/// One column of one foreign key, as either dialect's catalogue reports it.
///
/// A row per column rather than per constraint so that a composite key is
/// assembled here, in one place, from both dialects' orderings —
/// `information_schema` and `PRAGMA foreign_key_list` agree on neither the
/// column order nor how to aggregate it in SQL.
#[derive(sqlx::FromRow)]
struct ForeignKeyColumnRow {
    table_name: String,
    /// Groups the columns of one constraint together. Dialect-local and never
    /// compared across backends — see [`ForeignKey`].
    constraint_key: String,
    ordinal: i64,
    column_name: String,
    references_table: String,
    references_column: Option<String>,
    on_delete: String,
}

/// One primary-key column and whether the schema forbids NULL in it.
#[derive(sqlx::FromRow)]
struct PrimaryKeyColumnRow {
    table_name: String,
    column_name: String,
    not_null: bool,
}

// Both dialects' queries below skip `_sqlx_migrations`. It is sqlx's own
// bookkeeping table, created by the migrator rather than declared in either
// migration directory, and its two dialects genuinely differ: `version` is
// `BIGINT PRIMARY KEY` on SQLite, which is not the exact `INTEGER` spelling a
// rowid alias needs and so carries no implicit NOT NULL, while Postgres has it
// NOT NULL. Nothing a migration can write changes that, so reporting it would
// be a permanent failure over a table this codebase does not own.

/// Every foreign key Postgres declares, one row per column.
const PG_FOREIGN_KEY_COLUMNS: &str = "\
    SELECT c.conrelid::regclass::text AS table_name, \
           c.conname AS constraint_key, \
           x.ord AS ordinal, \
           a.attname AS column_name, \
           c.confrelid::regclass::text AS references_table, \
           fa.attname AS references_column, \
           CASE c.confdeltype \
                WHEN 'a' THEN 'NO ACTION' WHEN 'r' THEN 'RESTRICT' \
                WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' \
                WHEN 'd' THEN 'SET DEFAULT' END AS on_delete \
      FROM pg_constraint c \
      JOIN LATERAL unnest(c.conkey) WITH ORDINALITY AS x(attnum, ord) ON true \
      JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = x.attnum \
      JOIN pg_attribute fa ON fa.attrelid = c.confrelid AND fa.attnum = c.confkey[x.ord] \
     WHERE c.contype = 'f' AND c.connamespace = 'public'::regnamespace \
       AND c.conrelid::regclass::text <> '_sqlx_migrations'";

/// Every foreign key SQLite declares, one row per column.
const SQLITE_FOREIGN_KEY_COLUMNS: &str = "\
    SELECT m.name AS table_name, \
           CAST(f.id AS TEXT) AS constraint_key, \
           f.seq AS ordinal, \
           f.\"from\" AS column_name, \
           f.\"table\" AS references_table, \
           f.\"to\" AS references_column, \
           f.on_delete AS on_delete \
      FROM sqlite_master AS m \
      JOIN pragma_foreign_key_list(m.name) AS f \
     WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
       AND m.name <> '_sqlx_migrations'";

/// Every primary-key column Postgres declares, and its NOT NULL.
const PG_PRIMARY_KEY_COLUMNS: &str = "\
    SELECT c.conrelid::regclass::text AS table_name, \
           a.attname AS column_name, \
           a.attnotnull AS not_null \
      FROM pg_constraint c \
      JOIN LATERAL unnest(c.conkey) AS k(attnum) ON true \
      JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum \
     WHERE c.contype = 'p' AND c.connamespace = 'public'::regnamespace \
       AND c.conrelid::regclass::text <> '_sqlx_migrations'";

/// Every primary-key column SQLite declares, and its NOT NULL.
const SQLITE_PRIMARY_KEY_COLUMNS: &str = "\
    SELECT m.name AS table_name, \
           ti.name AS column_name, \
           ti.\"notnull\" AS not_null \
      FROM sqlite_master AS m \
      JOIN pragma_table_info(m.name) AS ti \
     WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
       AND m.name <> '_sqlx_migrations' AND ti.pk > 0";

/// Foreign keys Postgres declares that SQLite deliberately does not, and why.
///
/// An entry here is a promise that the gap is understood, not that it is
/// acceptable forever. The check asserts in both directions — an entry whose
/// key has since appeared on SQLite fails just as loudly as an undocumented
/// gap, so closing the gap forces the entry to be deleted rather than leaving a
/// permanent exemption behind.
const FOREIGN_KEYS_POSTGRES_ONLY: &[(&str, &str, &str)] = &[(
    "issues",
    "milestone_id",
    "TRA-9999 closed eleven of the twelve missing keys and left this one. \
     Re-measure with `PRAGMA foreign_key_list` before attempting it rather than \
     trusting a figure here: measured on the current schema, eleven foreign \
     keys across ten tables point at `issues`, and two of those TRA-9999 added \
     itself. SQLite fires ON DELETE actions during DROP TABLE, so rebuilding \
     `issues` means rebuilding every one of those tables alongside it, on top \
     of the 19 migrations that have touched `issues`, to gain one SET NULL. \
     Both backends accept the milestone delete either way; \
     what SQLite misses is the clearing of `issues.milestone_id` that \
     `project_service::delete_milestone` leaves entirely to the schema. See the \
     closing note in \
     apps/server/migrations-sqlite/20260803100000_dual_backend_fk_parity.sql.",
)];

/// Primary-key columns SQLite leaves nullable that Postgres does not, and why.
///
/// All three are `INTEGER PRIMARY KEY AUTOINCREMENT`, i.e. rowid aliases, where
/// binding NULL is the documented way to ask for the next value. Adding NOT
/// NULL would break every insert that does so, which
/// [`rowid_alias_primary_keys_still_accept_a_null_bind`] pins down. This is not
/// the legacy quirk the check is looking for — that one is a non-INTEGER
/// PRIMARY KEY silently missing its NOT NULL, which lets a row with no primary
/// key at all be inserted, and more than one, because NULLs do not compare
/// equal.
const NULLABLE_PRIMARY_KEYS_SQLITE_ONLY: &[(&str, &str, &str)] = &[
    ("sync_log", "sync_id", "rowid alias: INTEGER PRIMARY KEY AUTOINCREMENT"),
    ("user_auth_methods", "id", "rowid alias: INTEGER PRIMARY KEY AUTOINCREMENT"),
    ("workspace_users", "id", "rowid alias: INTEGER PRIMARY KEY AUTOINCREMENT"),
];

/// Read one dialect's foreign keys, assembling multi-column keys in ordinal
/// order.
async fn foreign_keys(db: &DbPool, query: &str, dialect: &str) -> BTreeSet<ForeignKey> {
    let rows: Vec<ForeignKeyColumnRow> = db_fetch_all!(db, ForeignKeyColumnRow, query)
        .unwrap_or_else(|e| panic!("read {dialect}'s foreign keys from its catalogue: {e}"));

    assert!(
        !rows.is_empty(),
        "{dialect} reported no foreign keys at all — this check cannot compare a \
         catalogue it failed to read, and reporting agreement here would be the \
         silent pass the whole suite exists to prevent"
    );

    let mut grouped: HashMap<(String, String), Vec<ForeignKeyColumnRow>> = HashMap::new();
    for row in rows {
        grouped
            .entry((row.table_name.clone(), row.constraint_key.clone()))
            .or_default()
            .push(row);
    }

    grouped
        .into_values()
        .map(|mut columns| {
            columns.sort_by_key(|column| column.ordinal);
            let first = columns
                .first()
                .expect("a group exists only because a column was pushed into it");

            let references_columns = columns
                .iter()
                .map(|column| {
                    column.references_column.clone().unwrap_or_else(|| {
                        panic!(
                            "{dialect} reports no target column for the foreign key on \
                             {}.{} -> {}. Every REFERENCES in both migration \
                             directories names its target column, and this check \
                             compares those names; a key relying on the implicit \
                             primary-key target needs the check taught to resolve it.",
                            first.table_name, column.column_name, first.references_table
                        )
                    })
                })
                .collect::<Vec<_>>()
                .join(",");

            ForeignKey {
                table: first.table_name.clone(),
                columns: columns
                    .iter()
                    .map(|column| column.column_name.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
                references_table: first.references_table.clone(),
                references_columns,
                on_delete: first.on_delete.clone(),
            }
        })
        .collect()
}

/// Read one dialect's primary-key columns that permit NULL.
async fn nullable_primary_key_columns(
    db: &DbPool,
    query: &str,
    dialect: &str,
) -> BTreeSet<(String, String)> {
    let rows: Vec<PrimaryKeyColumnRow> = db_fetch_all!(db, PrimaryKeyColumnRow, query)
        .unwrap_or_else(|e| panic!("read {dialect}'s primary-key columns: {e}"));

    assert!(
        !rows.is_empty(),
        "{dialect} reported no primary-key columns at all — this check cannot \
         compare a catalogue it failed to read"
    );

    rows.into_iter()
        .filter(|row| !row.not_null)
        .map(|row| (row.table_name, row.column_name))
        .collect()
}

/// Render a set of differences as one indented line each, for an assert message.
fn listed<T: std::fmt::Display>(items: impl IntoIterator<Item = T>) -> String {
    items.into_iter().map(|item| format!("\n    {item}")).collect()
}

/// The two dialects declare the same foreign keys, with the same ON DELETE.
///
/// This is the check that found TRA-9999, TRA-9969 and TRA-9990, and the one
/// that has to keep reporting no drift for them to stay closed. It runs against
/// two freshly migrated databases — `DbPool::connect` over
/// `apps/server/migrations` and over `apps/server/migrations-sqlite`, the same
/// calls the server makes at startup — so it compares the schemas that ship
/// rather than what the migration files appear to say. That distinction is the
/// point: earlier migrations rebuild tables, so a constraint declared in one
/// file need not survive into the final schema, and every attempt to measure
/// this drift by reading SQL got it wrong.
///
/// Written out rather than declared with `dual_backend_test!` because it needs
/// both backends at once; `#[ignore]`d on the same terms as every Postgres half
/// here, since without a Postgres there is nothing to compare against.
#[tokio::test]
#[ignore = "requires a live Postgres — see crates/trakkt-core/src/test_helpers/dual_backend.rs"]
async fn the_two_dialects_declare_the_same_foreign_keys() {
    on_postgres(|pg| async move {
        let sqlite = test_pool()
            .await
            .expect("open an in-memory SQLite pool and apply migrations-sqlite");

        let pg_keys = foreign_keys(&pg, PG_FOREIGN_KEY_COLUMNS, "Postgres").await;
        let sqlite_keys = foreign_keys(&sqlite, SQLITE_FOREIGN_KEY_COLUMNS, "SQLite").await;

        // Each documented exception has to be real on both sides. Without these
        // two assertions the list would only ever grow: an entry naming a key
        // Postgres no longer has, or one SQLite has since gained, would sit here
        // exempting nothing and nobody would find out.
        for (table, column, reason) in FOREIGN_KEYS_POSTGRES_ONLY {
            assert!(
                pg_keys.iter().any(|key| key.table == *table && key.columns == *column),
                "FOREIGN_KEYS_POSTGRES_ONLY exempts {table}.{column}, but Postgres \
                 declares no foreign key on that column. The exemption is stale — \
                 delete it. Recorded reason: {reason}"
            );
            assert!(
                !sqlite_keys.iter().any(|key| key.table == *table && key.columns == *column),
                "FOREIGN_KEYS_POSTGRES_ONLY exempts {table}.{column}, but SQLite now \
                 declares a foreign key on it. The gap is closed — delete the \
                 exemption so this check compares the key like every other one. \
                 Recorded reason: {reason}"
            );
        }

        let expected: BTreeSet<ForeignKey> = pg_keys
            .iter()
            .filter(|key| {
                !FOREIGN_KEYS_POSTGRES_ONLY
                    .iter()
                    .any(|(table, column, _)| key.table == *table && key.columns == *column)
            })
            .cloned()
            .collect();

        let missing: Vec<&ForeignKey> = expected.difference(&sqlite_keys).collect();
        let extra: Vec<&ForeignKey> = sqlite_keys.difference(&expected).collect();

        assert!(
            missing.is_empty() && extra.is_empty(),
            "the two dialects declare different foreign keys.\n\
             \n\
             Declared on Postgres, not matched on SQLite:{}\n\
             \n\
             Declared on SQLite, not matched on Postgres:{}\n\
             \n\
             A key listed on both sides differs only in ON DELETE, which is the \
             shape that ships green and breaks on one backend: the parent delete \
             succeeds in production and is rejected on SQLite. Production runs \
             Postgres, so Postgres is the reference and the SQLite migration is \
             what moves. A gap that is genuinely intended goes in \
             FOREIGN_KEYS_POSTGRES_ONLY with its reasoning.",
            listed(&missing),
            listed(&extra)
        );
    })
    .await;
}

/// The two dialects agree on which primary-key columns permit NULL.
///
/// SQLite gives a non-`INTEGER PRIMARY KEY` no implicit NOT NULL — a legacy
/// quirk that made a row with no primary key insertable into `feedback`,
/// `issue_activities` and `notification_preferences`, and more than one of
/// them, since NULLs do not compare equal. Postgres has never permitted it.
/// TRA-10000.
#[tokio::test]
#[ignore = "requires a live Postgres — see crates/trakkt-core/src/test_helpers/dual_backend.rs"]
async fn the_two_dialects_agree_on_primary_key_nullability() {
    on_postgres(|pg| async move {
        let sqlite = test_pool()
            .await
            .expect("open an in-memory SQLite pool and apply migrations-sqlite");

        let pg_nullable =
            nullable_primary_key_columns(&pg, PG_PRIMARY_KEY_COLUMNS, "Postgres").await;
        let sqlite_nullable =
            nullable_primary_key_columns(&sqlite, SQLITE_PRIMARY_KEY_COLUMNS, "SQLite").await;

        assert!(
            pg_nullable.is_empty(),
            "Postgres declares primary-key columns that permit NULL, which it \
             should not be able to: {}",
            listed(pg_nullable.iter().map(|(table, column)| format!("{table}.{column}")))
        );

        for (table, column, reason) in NULLABLE_PRIMARY_KEYS_SQLITE_ONLY {
            assert!(
                sqlite_nullable.contains(&((*table).to_string(), (*column).to_string())),
                "NULLABLE_PRIMARY_KEYS_SQLITE_ONLY exempts {table}.{column}, but \
                 SQLite now forbids NULL there. Either the exemption is stale and \
                 should be deleted, or a migration has just made a rowid alias \
                 NOT NULL and broken every insert that binds NULL to get the next \
                 value. Recorded reason: {reason}"
            );
        }

        let undocumented: Vec<String> = sqlite_nullable
            .iter()
            .filter(|(table, column)| {
                !NULLABLE_PRIMARY_KEYS_SQLITE_ONLY
                    .iter()
                    .any(|(exempt_table, exempt_column, _)| {
                        table == exempt_table && column == exempt_column
                    })
            })
            .map(|(table, column)| format!("{table}.{column}"))
            .collect();

        assert!(
            undocumented.is_empty(),
            "SQLite permits NULL in primary-key columns Postgres does not:{}\n\
             \n\
             A TEXT PRIMARY KEY gets no implicit NOT NULL in SQLite, so rows with \
             no primary key — several of them — are insertable. Add NOT NULL in a \
             table rebuild. The only legitimate entries are rowid aliases, which \
             belong in NULLABLE_PRIMARY_KEYS_SQLITE_ONLY.",
            listed(&undocumented)
        );
    })
    .await;
}

/// The three rowid aliases still take a NULL bind and assign a value.
///
/// The counterweight to [`the_two_dialects_agree_on_primary_key_nullability`]:
/// that check names three columns SQLite may leave nullable, and this one is why
/// it must. `INTEGER PRIMARY KEY AUTOINCREMENT` is an alias for the rowid, and
/// binding NULL is how a caller asks for the next value — `write_sync_entry_in_tx`
/// and the auth-method and membership inserts all rely on it. A future rebuild
/// that swept these up with the TEXT primary keys would break every one.
///
/// SQLite-only, and not a `dual_backend_test!` pair, because the claim is about
/// SQLite's rowid rule. The Postgres columns are `bigint NOT NULL DEFAULT
/// nextval(...)`, where a DEFAULT applies to an *omitted* column and an explicit
/// NULL is rejected — so the same body would assert the opposite there.
#[tokio::test]
async fn rowid_alias_primary_keys_still_accept_a_null_bind() {
    let db = test_pool()
        .await
        .expect("open an in-memory SQLite pool and apply migrations-sqlite");

    seed_user(&db, USER, "rowid@example.test")
        .await
        .expect("seed the user the membership and auth-method rows hang off");
    seed_workspace(&db, WORKSPACE, USER)
        .await
        .expect("seed the workspace the membership and sync entries hang off");

    // seed_workspace already enrolled USER, so this is a second membership for a
    // second user, inserted here rather than through the helper because the
    // point is the explicit NULL bind on `id`.
    seed_user(&db, "usr_rowid_second", "rowid2@example.test")
        .await
        .expect("seed the second user its membership row names");

    db_execute!(
        &db,
        "INSERT INTO workspace_users (id, workspace_id, user_id, role, active, created_at) \
         VALUES (NULL, $1, $2, 'member', 1, datetime('now'))",
        WORKSPACE,
        "usr_rowid_second"
    )
    .expect("insert a workspace_users row binding NULL to its rowid-alias id");

    db_execute!(
        &db,
        "INSERT INTO user_auth_methods (id, user_id, auth_type, auth_data, created_at) \
         VALUES (NULL, $1, 'password', 'argon2-hash-placeholder', datetime('now'))",
        USER
    )
    .expect("insert a user_auth_methods row binding NULL to its rowid-alias id");

    db_execute!(
        &db,
        "INSERT INTO sync_log (sync_id, workspace_id, entity_type, entity_id, action, created_at) \
         VALUES (NULL, $1, 'issue', 'iss_rowid', 'insert', datetime('now'))",
        WORKSPACE
    )
    .expect("insert a sync_log row binding NULL to its rowid-alias sync_id");

    for (table, column) in [
        ("workspace_users", "id"),
        ("user_auth_methods", "id"),
        ("sync_log", "sync_id"),
    ] {
        let unassigned: i64 = db_fetch_scalar!(
            &db,
            i64,
            &format!("SELECT COUNT(*) FROM {table} WHERE {column} IS NULL")
        )
        .unwrap_or_else(|e| panic!("count the {table} rows left with a NULL {column}: {e}"));

        assert_eq!(
            unassigned, 0,
            "{table}.{column} is an INTEGER PRIMARY KEY AUTOINCREMENT, so a NULL \
             bind must be replaced with the next value rather than stored. A row \
             still holding NULL means the rowid alias was lost — most likely to a \
             table rebuild that added NOT NULL, or one that changed the declared \
             type away from INTEGER."
        );
    }
}

// ─── ON DELETE behaviour the two dialects now share ──────────────────────────
//
// The four keys of TRA-9999's category B — the ones that existed on both
// backends with a different ON DELETE. Each body deletes a parent and asserts
// what happens to the child, so a rebuild that restores the constraint but gets
// the action wrong fails here rather than passing the structural check above.
//
// Every one of these bodies was run against the pre-migration SQLite schema and
// failed there, with the parent delete rejected outright by a NO ACTION key.

/// Free the workspace of the rows whose foreign keys are NO ACTION on purpose.
///
/// Deleting a workspace is blocked by `workspace_users.workspace_id`, and
/// `seed_workspace` writes exactly one such row — the owner's membership, which
/// is not optional dressing there because it is what decides who receives a
/// broadcast. Clearing it is setup for the assertion, not part of it: the
/// question each caller asks is what happens to its *child* rows, and this
/// removes the unrelated key that would otherwise reject the delete first and
/// make the test pass or fail for the wrong reason.
async fn release_workspace_memberships(db: &DbPool) {
    db_execute!(db, "DELETE FROM workspace_users WHERE workspace_id = $1", WORKSPACE)
        .expect("clear the owner membership that would otherwise reject the workspace delete");
}

dual_backend_test! {
    /// Deleting a team deletes the views scoped to it, and leaves the rest.
    ///
    /// `views.team_id` cascaded on Postgres and was NO ACTION on SQLite
    /// (TRA-9969), so a team with any saved view could be deleted in production
    /// and not on SQLite. A view with no team is a workspace-level view and has
    /// to survive, which is the second assertion — a cascade written against
    /// the wrong column would take it too.
    async fn deleting_a_team_deletes_the_views_scoped_to_it(db) {
        seed_user(db, USER, "views@example.test")
            .await
            .expect("seed the workspace owner the views are created by");
        seed_workspace(db, WORKSPACE, USER)
            .await
            .expect("seed the workspace the views belong to");
        seed_team(db, TEAM, WORKSPACE, TEAM_KEY)
            .await
            .expect("seed the team one of the views is scoped to");

        db_execute!(
            db,
            "INSERT INTO views (view_id, workspace_id, created_by, name, team_id) \
             VALUES ($1, $2, $3, 'Team view', $4)",
            "view_team", WORKSPACE, USER, TEAM
        )
        .expect("insert the team-scoped view the team delete must take with it");

        db_execute!(
            db,
            "INSERT INTO views (view_id, workspace_id, created_by, name, team_id) \
             VALUES ($1, $2, $3, 'Workspace view', NULL)",
            "view_workspace", WORKSPACE, USER
        )
        .expect("insert the workspace-level view the team delete must leave alone");

        db_execute!(db, "DELETE FROM teams WHERE team_id = $1", TEAM)
            .expect("delete the team — rejected outright before views.team_id cascaded");

        let remaining: Vec<String> = view_ids(db).await;
        assert_eq!(
            remaining, vec!["view_workspace".to_string()],
            "deleting a team must delete exactly the views scoped to it. The \
             team-scoped view surviving means team_id is not cascading; the \
             workspace-level view disappearing means the cascade is on the wrong \
             column."
        );
    }
}

dual_backend_test! {
    /// Deleting a user deletes their notification preferences.
    ///
    /// `notification_preferences.user_id` cascaded on Postgres and was NO ACTION
    /// on SQLite, so a user who had ever opened the notification settings page
    /// could be deleted in production and not on SQLite.
    ///
    /// The user deleted here is a second one that owns nothing. `users` is the
    /// target of NO ACTION keys from `workspaces.owner_user_id` and
    /// `workspace_users.user_id` among others — both of which the seeded owner
    /// holds — and either would reject the delete before the cascade under test
    /// was reached.
    async fn deleting_a_user_deletes_their_notification_preferences(db) {
        const OTHER_USER: &str = "usr_prefs_other";

        seed_user(db, USER, "prefs-owner@example.test")
            .await
            .expect("seed the workspace owner whose preferences must survive");
        seed_workspace(db, WORKSPACE, USER)
            .await
            .expect("seed the workspace both preference rows are scoped to");
        seed_user(db, OTHER_USER, "prefs-other@example.test")
            .await
            .expect("seed the user with no workspace of their own, who is deleted below");

        seed_preferences(db, "pref_owner", USER).await;
        seed_preferences(db, "pref_other", OTHER_USER).await;

        db_execute!(db, "DELETE FROM users WHERE user_id = $1", OTHER_USER)
            .expect("delete the user — rejected before notification_preferences cascaded");

        let remaining: Vec<String> = preference_ids(db).await;
        assert_eq!(
            remaining, vec!["pref_owner".to_string()],
            "deleting a user must delete exactly their own preference row. The \
             deleted user's row surviving means user_id is not cascading; the \
             other user's row disappearing means the cascade is unscoped."
        );
    }
}

dual_backend_test! {
    /// Deleting a workspace deletes the notification preferences within it.
    ///
    /// `notification_preferences.workspace_id` cascaded on Postgres and was NO
    /// ACTION on SQLite.
    async fn deleting_a_workspace_deletes_its_notification_preferences(db) {
        seed_user(db, USER, "prefs-ws@example.test")
            .await
            .expect("seed the workspace owner the preference row belongs to");
        seed_workspace(db, WORKSPACE, USER)
            .await
            .expect("seed the workspace being deleted");

        seed_preferences(db, "pref_ws", USER).await;
        release_workspace_memberships(db).await;

        db_execute!(db, "DELETE FROM workspaces WHERE workspace_id = $1", WORKSPACE)
            .expect("delete the workspace — rejected before notification_preferences cascaded");

        assert!(
            preference_ids(db).await.is_empty(),
            "deleting a workspace must delete the notification preferences scoped \
             to it; a surviving row means workspace_id is not cascading"
        );
    }
}

dual_backend_test! {
    /// Deleting a workspace deletes the attachments within it.
    ///
    /// `attachments.workspace_id` cascaded on Postgres and was NO ACTION on
    /// SQLite, so a workspace holding any attachment could be deleted in
    /// production and not on SQLite.
    async fn deleting_a_workspace_deletes_its_attachments(db) {
        seed_user(db, USER, "attach@example.test")
            .await
            .expect("seed the user recorded as having uploaded the attachment");
        seed_workspace(db, WORKSPACE, USER)
            .await
            .expect("seed the workspace being deleted");

        db_execute!(
            db,
            "INSERT INTO attachments \
                 (attachment_id, workspace_id, filename, content_type, size_bytes, \
                  storage_path, uploaded_by) \
             VALUES ($1, $2, 'note.txt', 'text/plain', $3, 'ws/note.txt', $4)",
            "att_ws", WORKSPACE, 12_i64, USER
        )
        .expect("insert the attachment the workspace delete must take with it");

        release_workspace_memberships(db).await;

        db_execute!(db, "DELETE FROM workspaces WHERE workspace_id = $1", WORKSPACE)
            .expect("delete the workspace — rejected before attachments cascaded");

        let surviving: i64 = db_fetch_scalar!(db, i64, "SELECT COUNT(*) FROM attachments")
            .expect("count the attachments left after the workspace delete");
        assert_eq!(
            surviving, 0,
            "deleting a workspace must delete the attachments scoped to it; a \
             surviving row means workspace_id is not cascading"
        );
    }
}

dual_backend_test! {
    /// Linking an existing attachment to an issue records the junction row as
    /// its payload, on both dialects.
    ///
    /// `attach_to_issue` re-reads the row it just inserted, on the transaction,
    /// through a `CAST(created_at AS TEXT)` SELECT — and `issue_attachments.
    /// created_at` is `TIMESTAMPTZ` on Postgres and TEXT on SQLite while the row
    /// type declares `String` for both. Without the cast the Postgres decode
    /// fails and the whole attach fails with it, which is a defect confined to
    /// the arm every other test in the workspace never executes. The SQLite half
    /// of this pair would pass either way; that asymmetry is the reason it is
    /// here rather than only in `sync_log_service`'s own tests.
    ///
    /// Asserted on the decoded value, not the stored bytes: Postgres parses JSONB
    /// and re-serialises it, so `{"a":1}` reads back as `{"a": 1}`.
    async fn a_link_to_an_existing_attachment_carries_the_junction_row(db) {
        seed_tenancy(db).await;
        let issue = create_issue(db, "Holds an attachment").await;

        db_execute!(
            db,
            "INSERT INTO attachments \
                 (attachment_id, workspace_id, filename, content_type, size_bytes, \
                  storage_path, uploaded_by) \
             VALUES ($1, $2, 'diagram.png', 'image/png', $3, 'ws/diagram.png', $4)",
            "att_link", WORKSPACE, 4096_i64, USER
        )
        .expect("insert the attachment the link points at");

        // Taken after the issue exists, so the entries below are the attach's
        // and nothing else — which also states its entry count.
        let watermark = sync_watermark(db).await;

        trakkt_auth::attachment_service::attach_to_issue(
            db, WORKSPACE, &issue.issue_id, "att_link", None,
        )
        .await
        .expect("link the existing attachment to the issue");

        let entries = entries_above(db, watermark).await;
        assert_eq!(
            triples(&entries),
            vec![(
                entity_types::ISSUE_ATTACHMENT.to_owned(),
                format!("{}:att_link", issue.issue_id),
                "insert".to_owned(),
            )],
            "an attach writes exactly one sync entry, naming the link it made"
        );

        let data = entries[0].data.as_deref().unwrap_or_else(|| {
            panic!(
                "sync entry {} ({} {}) has no payload — `cache/apply.rs` drops a \
                 data-less insert before its entity match, so the link would reach no \
                 client at all",
                entries[0].sync_id, entries[0].entity_type, entries[0].entity_id
            )
        });
        let link: trakkt_types::models::IssueAttachment = serde_json::from_str(data)
            .unwrap_or_else(|e| panic!("the stored payload is not an IssueAttachment: {e} — {data}"));

        assert_eq!(link.issue_id, issue.issue_id);
        assert_eq!(link.attachment_id, "att_link");
        assert!(
            !link.created_at.is_empty(),
            "the payload is built from the re-read, so the DB-assigned created_at \
             has to survive the cast on both dialects; got {link:?}"
        );
    }
}

/// Insert a notification-preferences row for `user_id` in [`WORKSPACE`].
async fn seed_preferences(db: &DbPool, preference_id: &str, user_id: &str) {
    db_execute!(
        db,
        "INSERT INTO notification_preferences (preference_id, user_id, workspace_id) \
         VALUES ($1, $2, $3)",
        preference_id, user_id, WORKSPACE
    )
    .unwrap_or_else(|e| panic!("insert the notification preferences {preference_id}: {e}"));
}

/// Every surviving `views.view_id`, ordered so assertions can compare directly.
async fn view_ids(db: &DbPool) -> Vec<String> {
    #[derive(sqlx::FromRow)]
    struct Row {
        view_id: String,
    }
    db_fetch_all!(db, Row, "SELECT view_id FROM views ORDER BY view_id")
        .expect("read the views left after the delete")
        .into_iter()
        .map(|row| row.view_id)
        .collect()
}

/// Every surviving `notification_preferences.preference_id`, ordered.
async fn preference_ids(db: &DbPool) -> Vec<String> {
    #[derive(sqlx::FromRow)]
    struct Row {
        preference_id: String,
    }
    db_fetch_all!(
        db,
        Row,
        "SELECT preference_id FROM notification_preferences ORDER BY preference_id"
    )
    .expect("read the notification preferences left after the delete")
    .into_iter()
    .map(|row| row.preference_id)
    .collect()
}

// ─── Deleting an issue takes its dependent rows with it ──────────────────────
//
// TRA-9990's two keys, `issue_activities.issue_id` and `github_links.issue_id`.
// Both were category A — absent from SQLite entirely — so the failure mode
// before this migration is an orphan rather than a rejection: the issue
// disappears, and its activity feed and GitHub links stay behind naming an id
// no row has. Nothing errors, on either backend. That is why the assertions
// below count surviving rows instead of expecting a rejected delete.
//
// The structural check above already guards that these two keys exist and
// cascade. This body is the runtime counterpart: it fails if the constraint is
// declared and the rows nevertheless survive.

/// How many rows of `table` still name `issue_id`.
///
/// `table` is interpolated rather than bound because a table name cannot be a
/// bind parameter; every caller passes a literal from this file.
async fn rows_naming_issue(db: &DbPool, table: &str, issue_id: &str) -> i64 {
    db_fetch_scalar!(
        db,
        i64,
        &format!("SELECT COUNT(*) FROM {table} WHERE issue_id = $1"),
        issue_id
    )
    .unwrap_or_else(|e| panic!("count the {table} rows still naming issue {issue_id}: {e}"))
}

dual_backend_test! {
    /// Deleting an issue deletes its activity rows and its GitHub links.
    ///
    /// Both cascades are asserted in one body because they are one ticket and
    /// one delete: splitting them would seed the same issue twice to assert two
    /// halves of the same statement. The counts are checked before the delete as
    /// well as after — without that, a seed that silently failed would leave
    /// both afterwards-counts at zero and the test would pass having proved
    /// nothing.
    async fn deleting_an_issue_deletes_its_activities_and_github_links(db) {
        seed_tenancy(db).await;
        let issue = create_issue(db, "An issue carrying an activity and a GitHub link").await;
        // Bound as `&str` rather than moved: `db_execute!` binds by value, and
        // the same id is needed by four statements and four counts below.
        let issue_id = issue.issue_id.as_str();

        db_execute!(
            db,
            "INSERT INTO issue_activities \
                 (activity_id, issue_id, workspace_id, actor_id, action_type, field) \
             VALUES ($1, $2, $3, $4, 'updated', 'title')",
            "act_cascade", issue_id, WORKSPACE, USER
        )
        .expect("insert the activity row the issue delete must take with it");

        // github_links.installation_id is NOT NULL and now references
        // github_installations, which in turn references github_apps — so the
        // link cannot be seeded without the chain above it.
        db_execute!(
            db,
            "INSERT INTO github_apps \
                 (github_app_id, app_id, app_name, client_id, client_secret_encrypted, \
                  private_key_encrypted, webhook_secret_encrypted) \
             VALUES ($1, $2, 'Trakkt Dialect Suite', 'client-id', 'enc', 'enc', 'enc')",
            "gha_cascade", 4242_i64
        )
        .expect("seed the GitHub App the installation hangs off");

        db_execute!(
            db,
            "INSERT INTO github_installations \
                 (installation_id, workspace_id, github_app_id, github_installation_id, \
                  account_login, account_type) \
             VALUES ($1, $2, $3, $4, 'octocat', 'User')",
            "ghi_cascade", WORKSPACE, "gha_cascade", 99_i64
        )
        .expect("seed the installation the link hangs off");

        db_execute!(
            db,
            "INSERT INTO github_links \
                 (link_id, workspace_id, issue_id, installation_id, link_type, \
                  repo_full_name, ref_identifier, url) \
             VALUES ($1, $2, $3, $4, 'pull_request', 'octocat/trakkt', '7', \
                     'https://github.test/octocat/trakkt/pull/7')",
            "ghl_cascade", WORKSPACE, issue_id, "ghi_cascade"
        )
        .expect("insert the GitHub link the issue delete must take with it");

        assert_eq!(
            rows_naming_issue(db, "issue_activities", issue_id).await, 1,
            "the activity row must exist before the delete, or the assertion after \
             it proves nothing"
        );
        assert_eq!(
            rows_naming_issue(db, "github_links", issue_id).await, 1,
            "the GitHub link must exist before the delete, or the assertion after \
             it proves nothing"
        );

        db_execute!(db, "DELETE FROM issues WHERE issue_id = $1", issue_id)
            .expect("delete the issue the activity row and the GitHub link belong to");

        assert_eq!(
            rows_naming_issue(db, "issue_activities", issue_id).await, 0,
            "deleting an issue must delete its activity rows. A surviving row is an \
             orphan naming an issue_id no row has — which is what SQLite did before \
             issue_activities.issue_id existed at all, silently and without error."
        );
        assert_eq!(
            rows_naming_issue(db, "github_links", issue_id).await, 0,
            "deleting an issue must delete its GitHub links. A surviving row is an \
             orphan naming an issue_id no row has — which is what SQLite did before \
             github_links.issue_id existed at all, silently and without error."
        );
    }
}

// ─── A row with no primary key ───────────────────────────────────────────────
//
// TRA-10000. Three TEXT primary keys carried no NOT NULL on SQLite, so a row
// with no primary key was insertable — and several, since NULLs do not compare
// equal, which the UNIQUE-looking primary key does nothing to prevent.
//
// Each body inserts a row that is valid in every other respect, so that NOT NULL
// is the only constraint that can reject it. The assertion checks the message
// says so: a row rejected by a foreign key instead would otherwise report the
// same pass, and these tables gained foreign keys in the same migration.

/// Assert `outcome` is a NOT NULL rejection naming `table`.`column`.
///
/// Takes the whole `Result` rather than the error, because `DbQueryResult` has
/// no `Debug` and `expect_err` needs one — and because the success arm deserves
/// the message it gets here rather than a derived one.
///
/// Postgres says `null value in column "id" of relation "feedback" violates
/// not-null constraint`; SQLite says `NOT NULL constraint failed: feedback.id`.
/// Both name the table and the column and both contain "null", which is all
/// this needs — and neither says "foreign key", which is the wrong-reason pass
/// worth ruling out explicitly.
fn assert_rejected_for_null_primary_key(
    outcome: Result<trakkt_core::db::DbQueryResult, sqlx::Error>,
    table: &str,
    column: &str,
) {
    let error = match outcome {
        Err(error) => error,
        Ok(_) => panic!(
            "inserting a {table} row with a NULL {column} was accepted. {column} is \
             a TEXT PRIMARY KEY, which SQLite gives no implicit NOT NULL, so the \
             table now holds a row with no primary key — and will take more, since \
             NULLs do not compare equal."
        ),
    };
    let message = error.to_string().to_lowercase();

    assert!(
        !message.contains("foreign key"),
        "the insert into {table} was rejected by a foreign key, not by NOT NULL on \
         {column}, so it says nothing about the primary key: {error}"
    );
    assert!(
        message.contains("null") && message.contains(column) && message.contains(table),
        "the insert into {table} must be rejected by NOT NULL on {column}, and the \
         rejection must name them; got: {error}"
    );
}

dual_backend_test! {
    /// A feedback row with no id is rejected.
    async fn feedback_rejects_a_null_primary_key(db) {
        seed_user(db, USER, "feedback-null@example.test")
            .await
            .expect("seed the user the feedback row names");
        seed_workspace(db, WORKSPACE, USER)
            .await
            .expect("seed the workspace the feedback row names");

        let outcome = db_execute!(
            db,
            "INSERT INTO feedback (id, user_id, workspace_id, feedback_type, description) \
             VALUES (NULL, $1, $2, 'bug', 'a report with no primary key')",
            USER, WORKSPACE
        );

        assert_rejected_for_null_primary_key(outcome, "feedback", "id");
    }
}

dual_backend_test! {
    /// An issue_activities row with no activity_id is rejected.
    async fn issue_activities_rejects_a_null_primary_key(db) {
        seed_tenancy(db).await;
        let issue = create_issue(db, "An issue for the activity row to reference").await;

        let outcome = db_execute!(
            db,
            "INSERT INTO issue_activities (activity_id, issue_id, workspace_id, action_type) \
             VALUES (NULL, $1, $2, 'created')",
            issue.issue_id, WORKSPACE
        );

        assert_rejected_for_null_primary_key(outcome, "issue_activities", "activity_id");
    }
}

dual_backend_test! {
    /// A notification_preferences row with no preference_id is rejected.
    async fn notification_preferences_rejects_a_null_primary_key(db) {
        seed_user(db, USER, "prefs-null@example.test")
            .await
            .expect("seed the user the preference row names");
        seed_workspace(db, WORKSPACE, USER)
            .await
            .expect("seed the workspace the preference row names");

        let outcome = db_execute!(
            db,
            "INSERT INTO notification_preferences (preference_id, user_id, workspace_id) \
             VALUES (NULL, $1, $2)",
            USER, WORKSPACE
        );

        assert_rejected_for_null_primary_key(outcome, "notification_preferences", "preference_id");
    }
}

// ─── Deleting a project reports the rows its cascade removes ─────────────────
//
// TRA-9971. `DELETE FROM projects` empties `project_members`,
// `project_milestones` and `project_updates` through `ON DELETE CASCADE` and
// clears `issues.project_id` through `ON DELETE SET NULL`, all without the code
// learning what it destroyed. `sync_delta` replays entity-scoped actions, so an
// entity that never receives one is never evicted from a client's IndexedDB
// cache: a browser that did not perform the delete kept the project's members,
// milestones and posted updates forever.
//
// Run on both backends because the cascade is not identical on them.
// `issues.milestone_id` has an `ON DELETE SET NULL` foreign key on Postgres and
// no foreign key at all on SQLite — the twelfth of the twelve keys
// `migrations-sqlite/20260803100000_dual_backend_fk_parity.sql` measured, and
// the one it deliberately left outstanding. The entry *count* is what must not
// vary by dialect, and only running both proves it does not.

/// A second workspace member, so the project has more than one membership row
/// to cascade and the two entity ids have to be distinguished.
const SECOND_USER: &str = "usr_dialect_second";

/// One `sync_log` row as the cascade assertions read it.
#[derive(sqlx::FromRow)]
struct CascadeEntry {
    sync_id: i64,
    entity_type: String,
    entity_id: String,
    action: String,
    data: Option<String>,
}

/// The highest `sync_id` in the log, or 0 when it is empty.
///
/// Every assertion below is made against the rows above this watermark. Seeding
/// goes through the real services, which write entries of their own — a
/// whole-table read would drown the delete's output in its fixture's.
async fn sync_watermark(db: &DbPool) -> i64 {
    db_fetch_scalar!(db, i64, "SELECT COALESCE(MAX(sync_id), 0) FROM sync_log")
        .expect("read the current high-water mark of the sync log")
}

/// Every `sync_log` row written above `watermark`, oldest first.
async fn entries_above(db: &DbPool, watermark: i64) -> Vec<CascadeEntry> {
    db_fetch_all!(
        db,
        CascadeEntry,
        "SELECT sync_id, entity_type, entity_id, action, CAST(data AS TEXT) AS data \
         FROM sync_log WHERE sync_id > $1 ORDER BY sync_id ASC",
        watermark
    )
    .expect("read the sync entries the project delete wrote")
}

/// `(entity_type, entity_id, action)` for each row, sorted.
///
/// Sorted because only the *set* is specified. The entries are written in loop
/// order within each cascaded table, and no query below orders its ids, so the
/// order two members arrive in is the database's business and not a thing to
/// assert. Sorting also makes a duplicated entry — the same issue reached
/// through both of the detach predicates — visible rather than absorbed.
fn triples(entries: &[CascadeEntry]) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = entries
        .iter()
        .map(|e| {
            (
                e.entity_type.clone(),
                e.entity_id.clone(),
                e.action.clone(),
            )
        })
        .collect();
    out.sort();
    out
}

/// Create an issue attached to `project_id` and/or `milestone_id`.
///
/// `create_issue` above hardcodes both to `None`; this cascade needs issues that
/// hold one, the other, or both, so the detach predicates can be told apart.
async fn create_attached_issue(
    db: &DbPool,
    title: &str,
    project_id: Option<&str>,
    milestone_id: Option<&str>,
) -> Issue {
    trakkt_auth::issue_service::create_issue(
        db,
        &CreateIssueParams {
            workspace_id: WORKSPACE.to_owned(),
            team_id: TEAM.to_owned(),
            creator_id: USER.to_owned(),
            title: title.to_owned(),
            description: Some(format!("the body of {title}")),
            priority: 0,
            assignee_id: None,
            due_date: None,
            label_ids: Vec::new(),
            project_id: project_id.map(str::to_owned),
            milestone_id: milestone_id.map(str::to_owned),
            estimate: None,
        },
        None,
    )
    .await
    .expect("create the issue the project cascade detaches")
}

/// A project with `name`, plus one member, one milestone and one posted update.
///
/// Seeded through the real services so every row is exactly what production
/// writes — including the `sync_log` entries, which is what makes the cached
/// rows this test is about genuinely reachable.
///
/// Returns `(project_id, milestone_id, update_id)`.
async fn seed_project_with_children(
    db: &DbPool,
    name: &str,
    member: &str,
) -> (String, String, String) {
    let project = trakkt_auth::project_service::create_project(
        db,
        &trakkt_auth::project_service::CreateProjectParams {
            workspace_id: WORKSPACE,
            name,
            description: None,
            icon: None,
            color: None,
            lead_id: None,
            start_date: None,
            target_date: None,
        },
        None,
    )
    .await
    .expect("create the project the cascade assertions are made against");

    trakkt_auth::project_service::add_project_member(
        db,
        &project.project_id,
        member,
        "member",
        WORKSPACE,
        None,
    )
    .await
    .expect("add the member the cascade must report the removal of");

    let milestone = trakkt_auth::project_service::create_milestone(
        db,
        &project.project_id,
        &format!("{name} milestone"),
        None,
        None,
        None,
        WORKSPACE,
    )
    .await
    .expect("create the milestone the cascade must report the removal of");

    let update = trakkt_auth::project_service::create_project_update(
        db,
        &project.project_id,
        USER,
        "on_track",
        Some("posted before the delete"),
        None,
        WORKSPACE,
    )
    .await
    .expect("post the update the cascade must report the removal of");

    (project.project_id, milestone.milestone_id, update.update_id)
}

dual_backend_test! {
    /// Every row a project delete cascades away gets a sync entry naming it, and
    /// every issue it merely detaches gets an update carrying the new state.
    ///
    /// The control project is not decoration. Without it the assertion could not
    /// tell "the cascade reported exactly its own rows" from "the cascade
    /// reported every project row in the workspace", and the second is a
    /// considerably worse bug than the one being fixed.
    async fn deleting_a_project_reports_every_row_its_cascade_touches(db) {
        seed_tenancy(db).await;
        seed_user(db, SECOND_USER, "dialect-second@example.test")
            .await
            .expect("seed the project's second member");

        let (doomed, doomed_milestone, doomed_update) =
            seed_project_with_children(db, "Doomed", USER).await;
        // A second membership, so an implementation reporting only the first row
        // of each table is caught.
        trakkt_auth::project_service::add_project_member(
            db, &doomed, SECOND_USER, "member", WORKSPACE, None,
        )
        .await
        .expect("add the project's second member");

        let (survivor, survivor_milestone, survivor_update) =
            seed_project_with_children(db, "Survivor", SECOND_USER).await;

        // The three shapes of detachment, plus one issue that is neither.
        let own = create_attached_issue(db, "In the project", Some(&doomed), None).await;
        let both =
            create_attached_issue(db, "In the project, on its milestone", Some(&doomed), Some(&doomed_milestone))
                .await;
        // Not in the project, but holding one of its milestones. Nothing in
        // `create_issue` or `update_issue` requires a milestone to belong to the
        // issue's own project, so this is reachable — and it is the case a
        // `project_id = $1` read alone would miss.
        let milestone_only =
            create_attached_issue(db, "On its milestone only", None, Some(&doomed_milestone)).await;
        let untouched =
            create_attached_issue(db, "In the other project", Some(&survivor), None).await;

        let watermark = sync_watermark(db).await;

        trakkt_auth::project_service::delete_project(db, &doomed, None)
            .await
            .expect("delete the project in the browser that owns the tab");

        let entries = entries_above(db, watermark).await;

        let mut expected: Vec<(String, String, String)> = vec![
            (entity_types::PROJECT.into(), doomed.clone(), "delete".into()),
            (entity_types::PROJECT_MEMBER.into(), format!("{doomed}:{USER}"), "delete".into()),
            (entity_types::PROJECT_MEMBER.into(), format!("{doomed}:{SECOND_USER}"), "delete".into()),
            (entity_types::PROJECT_MILESTONE.into(), doomed_milestone.clone(), "delete".into()),
            (entity_types::PROJECT_UPDATE.into(), doomed_update.clone(), "delete".into()),
            (entity_types::ISSUE.into(), own.issue_id.clone(), "update".into()),
            (entity_types::ISSUE.into(), both.issue_id.clone(), "update".into()),
            (entity_types::ISSUE.into(), milestone_only.issue_id.clone(), "update".into()),
        ];
        expected.sort();

        assert_eq!(
            triples(&entries),
            expected,
            "the delete must report itself and every row it cascaded away, once each. \
             A missing member, milestone or update entry is a row that stays in every \
             other client's IndexedDB through every reconnect — that is TRA-9971. An \
             extra entry naming the surviving project's rows ({survivor}, \
             {survivor_milestone}, {survivor_update}) would evict rows that still exist."
        );

        // One transaction, stated the only way the log can state it: the ids form
        // a contiguous run. A gap would mean some other transaction's entry
        // interleaved, which for a single-threaded test means the cascade was
        // committed in more than one piece.
        let ids: Vec<i64> = entries.iter().map(|e| e.sync_id).collect();
        let first = *ids.first().expect("the delete must write at least one entry");
        assert_eq!(
            ids,
            (first..first + ids.len() as i64).collect::<Vec<i64>>(),
            "the cascade's entries must be a contiguous block of sync_ids — they are \
             written on one transaction, so nothing can be allocated between them"
        );

        // The detached issues carry their new state. A delete entry, or an update
        // with no payload, would be worse than nothing: `cache/apply.rs` drops a
        // data-less insert/update before it reaches IndexedDB, and a delete would
        // evict an issue the server still has.
        for entry in entries.iter().filter(|e| e.entity_type == entity_types::ISSUE) {
            let raw = entry
                .data
                .as_deref()
                .unwrap_or_else(|| panic!(
                    "the ISSUE update for {} must carry a payload — a data-less \
                     update is discarded by the client before it reaches the cache",
                    entry.entity_id
                ));
            let payload: serde_json::Value = serde_json::from_str(raw)
                .unwrap_or_else(|e| panic!("parsing the ISSUE payload {raw:?}: {e}"));
            assert_eq!(
                payload.get("project_id"),
                Some(&serde_json::Value::Null),
                "the payload for issue {} must show the project cleared; a payload \
                 read before the DELETE would still name {doomed}, and the client \
                 would put the issue straight back under a project it was just told \
                 to remove",
                entry.entity_id
            );
        }

        // Not vacuous: the untouched issue keeps its project, so "reported the
        // right issues" and "reported every issue" are distinguishable.
        let still_attached: Option<String> = db_fetch_scalar!(
            db,
            Option<String>,
            "SELECT project_id FROM issues WHERE issue_id = $1",
            &untouched.issue_id
        )
        .expect("read the untouched issue's project back");
        assert_eq!(
            still_attached.as_deref(),
            Some(survivor.as_str()),
            "the other project's issue must keep its project, or the assertions \
             above would pass against a delete that detached everything"
        );
    }
}

// ─── A rejected cascade entry rolls the whole cascade back ───────────────────

/// How many rows of `table` still belong to `project_id`.
///
/// `table` is interpolated rather than bound because a table name cannot be a
/// bind parameter; both callers pass a literal from this file.
async fn rows_naming_project(db: &DbPool, table: &str, project_id: &str) -> i64 {
    db_fetch_scalar!(
        db,
        i64,
        &format!("SELECT COUNT(*) FROM {table} WHERE project_id = $1"),
        project_id
    )
    .unwrap_or_else(|e| panic!("count the {table} rows still naming project {project_id}: {e}"))
}

/// `(members, milestones, updates)` still belonging to `project_id`.
async fn child_counts(db: &DbPool, project_id: &str) -> (i64, i64, i64) {
    (
        rows_naming_project(db, "project_members", project_id).await,
        rows_naming_project(db, "project_milestones", project_id).await,
        rows_naming_project(db, "project_updates", project_id).await,
    )
}

dual_backend_test! {
    /// A rejected sync entry rolls the whole cascade back — probed once per
    /// entity type the cascade writes.
    ///
    /// The trigger is narrowed to one `entity_type` per pass, which is the whole
    /// point. `reject_sync_log_inserts` fails every insert, so it stops the
    /// cascade at its first entry and each pass would prove the same single
    /// thing: that the PROJECT entry is written inside the transaction. It would
    /// be green against an implementation that wrote nothing else at all —
    /// exactly the bug. Narrowing lets the entries before the probed type
    /// through, so each pass is a statement about the loop that writes *its*
    /// type and no other.
    ///
    /// One body rather than five, and one database rather than five, because
    /// every pass rolls back: the project and its children are exactly as they
    /// were when the next pass starts, which is what the assertions re-establish
    /// each time round.
    async fn a_rejected_entry_of_any_type_rolls_the_whole_project_cascade_back(db) {
        seed_tenancy(db).await;
        let (project, milestone, _update) =
            seed_project_with_children(db, "Rolled back", USER).await;
        let issue = create_attached_issue(db, "Detached and then not", Some(&project), None).await;

        let counts_before = child_counts(db, &project).await;
        assert_eq!(
            counts_before, (1, 1, 1),
            "the fixture must have one row in each cascaded table, or a rollback \
             assertion cannot tell a preserved row from a table that was empty \
             all along"
        );

        for probed in [
            entity_types::PROJECT,
            entity_types::PROJECT_MEMBER,
            entity_types::PROJECT_MILESTONE,
            entity_types::PROJECT_UPDATE,
            entity_types::ISSUE,
        ] {
            let watermark = sync_watermark(db).await;
            reject_sync_log_inserts_of_type(db, probed).await;

            // Destructured rather than `expect_err`, so the success case can name
            // the entity type this pass is probing. `expect_err` takes a fixed
            // string, and "the delete succeeded" is the same sentence for all
            // five passes — which is precisely the confusion the narrowed trigger
            // exists to remove.
            let Err(err) = trakkt_auth::project_service::delete_project(db, &project, None).await
            else {
                panic!(
                    "the trigger installed for this pass rejects every {probed} sync \
                     entry, and the delete succeeded anyway — so no {probed} entry was \
                     written at all. Every rollback assertion below would be vacuous \
                     for {probed}, and a client would never be told to evict it."
                );
            };
            assert!(
                err.to_string().contains("sync_log insert rejected"),
                "the {probed} pass must fail on the rejected sync entry rather than \
                 on something else; got: {err}"
            );

            clear_sync_log_rejection(db).await;

            let survived: i64 = db_fetch_scalar!(
                db,
                i64,
                "SELECT COUNT(*) FROM projects WHERE project_id = $1",
                &project
            )
            .expect("count the project after the rejected delete");
            assert_eq!(
                survived, 1,
                "rejecting the {probed} entry must roll the DELETE back. A project \
                 removed with no entry to replay its removal stays on every other \
                 client forever, and no later delta can repair it — the row it would \
                 have to re-read is gone."
            );

            assert_eq!(
                child_counts(db, &project).await,
                counts_before,
                "rejecting the {probed} entry must roll the cascade back too — the \
                 member, milestone and update rows are destroyed by foreign keys the \
                 same statement fires, so they unwind with it or not at all"
            );

            let attached: Option<String> = db_fetch_scalar!(
                db,
                Option<String>,
                "SELECT project_id FROM issues WHERE issue_id = $1",
                &issue.issue_id
            )
            .expect("read the issue's project after the rejected delete");
            assert_eq!(
                attached.as_deref(),
                Some(project.as_str()),
                "rejecting the {probed} entry must restore the issue's project too; \
                 an issue detached by a rolled-back delete would show as unassigned \
                 with nothing on the wire to explain it"
            );

            let orphans = entries_above(db, watermark).await;
            assert!(
                orphans.is_empty(),
                "rejecting the {probed} entry must leave no partial entry behind — \
                 the entries written before it are in the same transaction and unwind \
                 with it; found {:?}",
                triples(&orphans)
            );
        }

        // The passes above all failed. The same call with no trigger installed
        // must succeed, or every assertion here would hold against a
        // `delete_project` that could never delete anything.
        trakkt_auth::project_service::delete_project(db, &project, None)
            .await
            .expect("with no trigger installed the same delete must succeed");
        assert_eq!(
            child_counts(db, &project).await,
            (0, 0, 0),
            "the successful delete must actually empty the cascaded tables"
        );
        let milestone_gone: i64 = db_fetch_scalar!(
            db,
            i64,
            "SELECT COUNT(*) FROM project_milestones WHERE milestone_id = $1",
            &milestone
        )
        .expect("count the milestone after the successful delete");
        assert_eq!(milestone_gone, 0, "the milestone must be gone with its project");
    }
}

// ─── Notification state changes reach exactly their recipient ────────────────
//
// TRA-9974. The notification state-change entry points open a transaction,
// select the rows their predicate matches, UPDATE them and record one `sync_log`
// entry per row, all before the commit. Everything dialect-shaped in that path is
// reached only from here: the `read` / `deleted_at` predicates are built from
// `sql_compat::bool_true`, `bool_false` and `now()`; the id list goes through
// `in_clause_placeholders`, so the bind indices of the `IN` clause are computed
// rather than written out; the read-back runs `NOTIFICATION_SELECT` on the open
// transaction, whose `CAST(n.deleted_at AS TEXT)` exists because Postgres will
// not decode a TIMESTAMP as TEXT; and the entry lands in `sync_log.data`, which
// is JSONB on Postgres and TEXT on SQLite.
//
// The rest of the workspace's coverage for these functions is in
// `sync_log_service`'s SQLite-only test module, so none of the above had ever
// been executed against Postgres. This is a regression guard, not a gap being
// closed — the assertions passed on both backends when first written.

/// The notification the state changes are made against, and the title every
/// payload has to carry back.
const NOTIFIED_ISSUE_TITLE: &str = "The issue the inbox names";

/// The four types the seeded notifications use, one each, so the four entries a
/// phase writes are four distinct rows rather than one row counted four times.
const NOTIFICATION_TYPES: [&str; 4] = [
    trakkt_auth::notification_service::TYPE_ASSIGNED,
    trakkt_auth::notification_service::TYPE_COMMENTED,
    trakkt_auth::notification_service::TYPE_STATUS_CHANGED,
    trakkt_auth::notification_service::TYPE_PRIORITY_CHANGED,
];

/// One `sync_log` row as the notification assertions read it.
///
/// `visibility_user_id` is the column `CascadeEntry` has no need of and this
/// body exists for: it is what keeps a notification out of every other member's
/// delta.
#[derive(sqlx::FromRow)]
struct NotificationEntry {
    entity_type: String,
    entity_id: String,
    action: String,
    visibility_user_id: Option<String>,
    data: Option<String>,
}

/// Create one notification per [`NOTIFICATION_TYPES`] entry for [`USER`],
/// returning their ids in table order.
///
/// Through the real service, so the rows carry whatever `create_notification`
/// actually writes; the ids come back from the table because it returns `()`.
async fn seed_notifications(db: &DbPool, issue_id: &str) -> Vec<String> {
    for notification_type in NOTIFICATION_TYPES {
        trakkt_auth::notification_service::create_notification(
            db,
            WORKSPACE,
            USER,
            issue_id,
            notification_type,
            Some(SECOND_USER),
            None,
            ActionSource::User,
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("seed the {notification_type} notification: {e}"));
    }

    #[derive(sqlx::FromRow)]
    struct Row {
        notification_id: String,
    }
    let ids: Vec<String> = db_fetch_all!(
        db,
        Row,
        "SELECT notification_id FROM notifications WHERE user_id = $1 ORDER BY notification_id",
        USER
    )
    .expect("read back the ids of the seeded notifications")
    .into_iter()
    .map(|row| row.notification_id)
    .collect();

    assert_eq!(
        ids.len(),
        NOTIFICATION_TYPES.len(),
        "the fixture must seed one notification per type, or a phase asserting \
         four entries is asserting something else"
    );
    ids
}

/// The `sync_log` rows written above `watermark`, checked for the shape all the
/// state-change entry points share, and returned as `(entity_id, payload)`
/// ordered by entity id.
///
/// The payload is decoded rather than compared as bytes. Postgres parses JSONB
/// on the way in and re-serialises it on the way out, so a payload written as
/// `{"read":true}` reads back as `{"read": true}` while SQLite hands back the
/// TEXT it was given — a byte comparison would fail on Postgres with nothing
/// wrong.
async fn notification_updates_above(
    db: &DbPool,
    watermark: i64,
    phase: &str,
) -> Vec<(String, serde_json::Value)> {
    let entries: Vec<NotificationEntry> = db_fetch_all!(
        db,
        NotificationEntry,
        "SELECT entity_type, entity_id, action, visibility_user_id, \
                CAST(data AS TEXT) AS data \
         FROM sync_log WHERE sync_id > $1 ORDER BY entity_id ASC",
        watermark
    )
    .unwrap_or_else(|e| panic!("read the sync entries {phase} wrote: {e}"));

    let mut decoded = Vec::new();
    for entry in entries {
        assert_eq!(
            (entry.entity_type.as_str(), entry.action.as_str()),
            (entity_types::NOTIFICATION, "update"),
            "{phase} must write NOTIFICATION `update` entries and nothing else. \
             `delete` is what issue_service's cascade writes when it physically \
             destroys a notification, and a client that cannot tell the two \
             apart evicts a row that was only hidden. Got {:?} for {}",
            (&entry.entity_type, &entry.action),
            entry.entity_id
        );
        assert_eq!(
            entry.visibility_user_id.as_deref(),
            Some(USER),
            "{phase} must address every entry to the recipient. A NULL here is \
             workspace-visible — the TRA-9920 leak — and every other member \
             replays one user's inbox. Entry for {}",
            entry.entity_id
        );

        let raw = entry.data.as_deref().unwrap_or_else(|| {
            panic!(
                "{phase} must persist a payload for {}: cache/apply.rs discards \
                 a data-less update before it reaches IndexedDB, so the entry \
                 would arrive and change nothing",
                entry.entity_id
            )
        });
        let payload: serde_json::Value = serde_json::from_str(raw)
            .unwrap_or_else(|e| panic!("parsing the {phase} payload {raw:?}: {e}"));

        assert_eq!(
            payload.get("issue_title").and_then(serde_json::Value::as_str),
            Some(NOTIFIED_ISSUE_TITLE),
            "{phase}'s payload must carry the joined issue title. The read-back \
             runs on the open transaction; a SELECT that lost \
             NOTIFICATION_SELECT's LEFT JOINs would hand the client an issue id \
             it has nothing to render. Got {payload}"
        );

        decoded.push((entry.entity_id, payload));
    }
    decoded
}

/// A `bool` field of a payload, or a panic naming the field and the phase.
fn payload_bool(payload: &serde_json::Value, field: &str, phase: &str) -> bool {
    payload
        .get(field)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or_else(|| {
            panic!("{phase}'s payload must carry a boolean `{field}`; got {payload}")
        })
}

dual_backend_test! {
    /// Notification state changes, each writing one recipient-scoped `update`
    /// per row, with the payload the client applies.
    ///
    /// Four `bulk_*` phases over the same four notifications — mark read, mark
    /// unread, dismiss, restore — for sixteen entries, then two `mark_as_read`
    /// calls on one of them. Each phase reads only the rows above its own
    /// watermark, so a phase that wrote none is caught rather than covered by
    /// its predecessor's.
    ///
    /// The `read` and `deleted_at` assertions are the point of running the
    /// phases in that order: `read` has to move `false → true → false` and
    /// `deleted_at` `NULL → stamped → NULL`, so an implementation that wrote a
    /// constant payload, or read the row back before its UPDATE, disagrees with
    /// one of the four.
    async fn notification_state_changes_log_one_recipient_scoped_update_each(db) {
        seed_tenancy(db).await;
        seed_second_workspace_member(db, SECOND_USER).await;
        let issue = create_issue(db, NOTIFIED_ISSUE_TITLE).await;
        let ids = seed_notifications(db, &issue.issue_id).await;

        // (phase name, the call, the `read` the payload must show, whether
        // `deleted_at` must be stamped). Driven from a list because the four
        // differ only in those three things, and a copy per phase is four places
        // for the shape assertions to drift apart.
        let mut all_entity_ids: Vec<String> = Vec::new();

        for (phase, expected_read, expect_deleted) in [
            ("bulk_mark_as_read", true, false),
            ("bulk_mark_as_unread", false, false),
            ("bulk_delete_notifications", false, true),
            ("bulk_restore_notifications", false, false),
        ] {
            let watermark = sync_watermark(db).await;

            let outcome = match phase {
                "bulk_mark_as_read" => {
                    trakkt_auth::notification_service::bulk_mark_as_read(db, &ids, USER, None).await
                }
                "bulk_mark_as_unread" => {
                    trakkt_auth::notification_service::bulk_mark_as_unread(db, &ids, USER, None)
                        .await
                }
                "bulk_delete_notifications" => {
                    trakkt_auth::notification_service::bulk_delete_notifications(
                        db, &ids, USER, None,
                    )
                    .await
                }
                _ => {
                    trakkt_auth::notification_service::bulk_restore_notifications(
                        db, &ids, USER, None,
                    )
                    .await
                }
            };
            outcome.unwrap_or_else(|e| panic!("{phase} over the four seeded notifications: {e}"));

            let entries = notification_updates_above(db, watermark, phase).await;

            let touched: Vec<String> =
                entries.iter().map(|(id, _)| id.clone()).collect();
            assert_eq!(
                touched, ids,
                "{phase} must write exactly one entry per notification it \
                 changed — no more, or a client applies an update twice; no \
                 fewer, or a tab that reconnects never learns the row moved"
            );

            for (entity_id, payload) in &entries {
                assert_eq!(
                    payload_bool(payload, "read", phase), expected_read,
                    "{phase}'s payload for {entity_id} must show the read state \
                     it just wrote. A payload read before the UPDATE carries the \
                     old value, and the client is told the row is unchanged"
                );
                assert_eq!(
                    payload.get("deleted_at").map(serde_json::Value::is_null),
                    Some(!expect_deleted),
                    "{phase}'s payload for {entity_id} must show deleted_at \
                     {}. The inbox filters on that field, so a stale one leaves \
                     a dismissed notification on screen. Got {payload}",
                    if expect_deleted { "stamped" } else { "cleared" }
                );
                assert_eq!(
                    payload.get("user_id").and_then(serde_json::Value::as_str),
                    Some(USER),
                    "{phase}'s payload for {entity_id} must name its recipient — \
                     it is what the visibility backfill reads, and what a client \
                     checks the row against. Got {payload}"
                );
            }

            all_entity_ids.extend(touched);
        }

        assert_eq!(
            all_entity_ids.len(),
            NOTIFICATION_TYPES.len() * 4,
            "the four phases must write sixteen entries between them; a phase \
             whose predicate excluded every row writes none, and the per-phase \
             assertions above would each be vacuous"
        );

        // `mark_as_read` is the odd one out and its docs say so: it carries no
        // read-state predicate, only `deleted_at IS NULL`, which setting `read`
        // leaves standing. So re-reading an already-read notification writes a
        // second entry, where every `bulk_*` phase above would have written
        // none. That is the claim `affected_notification_ids`' doc comment makes
        // about both backends, asserted here so it stays true.
        for attempt in ["the first read", "the same read again"] {
            let watermark = sync_watermark(db).await;
            trakkt_auth::notification_service::mark_as_read(db, &ids[0], USER, None)
                .await
                .unwrap_or_else(|e| panic!("mark_as_read on {attempt}: {e}"));

            let entries = notification_updates_above(db, watermark, attempt).await;
            let touched: Vec<String> = entries.iter().map(|(id, _)| id.clone()).collect();
            assert_eq!(
                touched, vec![ids[0].clone()],
                "{attempt} must write exactly one entry, for the one \
                 notification named. A predicate on `read` here would make the \
                 second attempt write none, and the doc comment on \
                 `affected_notification_ids` would be describing the wrong \
                 function"
            );
            assert!(
                payload_bool(&entries[0].1, "read", attempt),
                "{attempt} must leave the payload showing `read`: {:?}",
                entries[0].1
            );
        }

        // The persisted column is only half of it. `get_entries_since` is what a
        // reconnecting client actually calls, and it is a separate query with a
        // dialect arm of its own — a correct `visibility_user_id` filtered by a
        // wrong WHERE still leaks.
        let second_members_delta: Vec<String> = get_entries_since(db, WORKSPACE, SECOND_USER, 0, 10_000)
            .await
            .expect("read the delta a reconnecting second member would be sent")
            .into_iter()
            .filter(|action| action.entity_type == entity_types::NOTIFICATION)
            .map(|action| action.entity_id)
            .collect();
        assert!(
            second_members_delta.is_empty(),
            "the other member's delta must carry none of the recipient's \
             notifications, in any action: {second_members_delta:?}"
        );

        // Not vacuous: the recipient's own delta does carry them, so the
        // assertion above is about audience and not about the entries being
        // absent outright. Filtered to `Update` because create_notification
        // wrote an `Insert` for each of these same ids — an unfiltered check
        // would hold even if the four phases had written nothing at all.
        let recipients_updates: Vec<String> = get_entries_since(db, WORKSPACE, USER, 0, 10_000)
            .await
            .expect("read the delta the recipient would be sent")
            .into_iter()
            .filter(|action| {
                action.entity_type == entity_types::NOTIFICATION
                    && matches!(action.action, SyncActionType::Update)
            })
            .map(|action| action.entity_id)
            .collect();
        for id in &ids {
            assert!(
                recipients_updates.contains(id),
                "the recipient's own delta must replay the update for {id}; \
                 scoping that is too narrow leaves their other tabs stale \
                 through every reconnect: {recipients_updates:?}"
            );
        }
    }
}

// ─── Every favorite goes with its target ─────────────────────────────────────
//
// `favorites.target_id` is polymorphic TEXT with no foreign key in either
// dialect, so no cascade — declared or otherwise — removes a favorite when the
// thing it pins is deleted. TRA-10025 made each parent's delete path do it
// instead, which is only sound while every parent is enumerated. These tests are
// what hold that enumeration to its word.
//
// Run on both backends because the *reason* the two dialects behave alike here
// is worth re-checking rather than assuming: the second-order case below leans
// on `views.team_id ON DELETE CASCADE`, which Postgres has always had and SQLite
// only gained in `migrations-sqlite/20260803100000_dual_backend_fk_parity.sql`.

/// The user who pins things alongside [`USER`], so no assertion below can pass
/// against an implementation that handles one owner and stops.
const PINNING_USER: &str = "usr_dialect_pinner";

/// A favorite's owner, as the `sync_log` reports it.
#[derive(sqlx::FromRow)]
struct FavoriteEntry {
    entity_id: String,
    action: String,
    visibility_user_id: Option<String>,
}

/// How many favorites still point at `(target, target_id)`.
async fn favorites_naming(db: &DbPool, target: FavoriteTarget, target_id: &str) -> i64 {
    db_fetch_scalar!(
        db,
        i64,
        "SELECT COUNT(*) FROM favorites WHERE target_type = $1 AND target_id = $2",
        target.as_str(),
        target_id
    )
    .expect("count the favorites still naming the deleted target")
}

/// Every FAVORITE entry written above `watermark`, sorted by owner.
async fn favorite_entries_above(
    db: &DbPool,
    watermark: i64,
) -> Vec<(String, String, Option<String>)> {
    let rows: Vec<FavoriteEntry> = db_fetch_all!(
        db,
        FavoriteEntry,
        "SELECT entity_id, action, visibility_user_id FROM sync_log \
         WHERE sync_id > $1 AND entity_type = $2 ORDER BY sync_id ASC",
        watermark,
        entity_types::FAVORITE
    )
    .expect("read the FAVORITE entries the delete wrote");

    let mut out: Vec<(String, String, Option<String>)> = rows
        .into_iter()
        .map(|r| (r.entity_id, r.action, r.visibility_user_id))
        .collect();
    out.sort();
    out
}

/// Pin `(target, target_id)` for `user_id` and return the new `favorite_id`.
async fn pin(db: &DbPool, user_id: &str, target: FavoriteTarget, target_id: &str) -> String {
    trakkt_auth::favorite_service::add_favorite(db, user_id, WORKSPACE, target, target_id, None)
        .await
        .expect("pin the target the delete must unpin")
        .favorite_id
}

/// Create one instance of `target`, named `label` so two are distinguishable.
///
/// Exhaustive over [`FavoriteTarget`] on purpose — see
/// `every_favorite_target_is_deleted_with_its_target`.
async fn create_favoritable(db: &DbPool, target: FavoriteTarget, label: &str) -> String {
    match target {
        FavoriteTarget::Issue => create_issue(db, label).await.issue_id,
        FavoriteTarget::Project => {
            trakkt_auth::project_service::create_project(
                db,
                &trakkt_auth::project_service::CreateProjectParams {
                    workspace_id: WORKSPACE,
                    name: label,
                    description: None,
                    icon: None,
                    color: None,
                    lead_id: None,
                    start_date: None,
                    target_date: None,
                },
                None,
            )
            .await
            .expect("create the project to be pinned")
            .project_id
        }
        FavoriteTarget::Team => {
            // A team of its own, never `TEAM`: `delete_team` refuses to remove
            // the last team in a workspace, so the seeded one has to survive to
            // let this one go.
            trakkt_auth::team_service::create_team(
                db,
                &trakkt_auth::team_service::CreateTeamParams {
                    workspace_id: WORKSPACE,
                    name: label,
                    key: team_key_for(label),
                    description: None,
                    icon: None,
                    creator_id: None,
                },
                None,
            )
            .await
            .expect("create the team to be pinned")
            .team_id
        }
        FavoriteTarget::View => {
            // `team_id: None` — a workspace-level view. A team-scoped one would
            // be swept away by the Team case's `delete_team` instead of by
            // `delete_view`, which is a different cascade with its own test
            // below.
            trakkt_auth::view_service::create_view(
                db,
                &trakkt_auth::view_service::CreateViewParams {
                    workspace_id: WORKSPACE,
                    user_id: USER,
                    name: label,
                    icon: None,
                    filters: "{}",
                    display_options: "{}",
                    is_shared: true,
                    team_id: None,
                    position: 0,
                },
                None,
            )
            .await
            .expect("create the view to be pinned")
            .view_id
        }
    }
}

/// Delete `target_id` through the real service function for its type.
///
/// Exhaustive over [`FavoriteTarget`] on purpose — see
/// `every_favorite_target_is_deleted_with_its_target`. Going through the service
/// rather than a `DELETE` statement is the point: a raw statement would prove
/// only that SQL removes rows, and it is the service layer that owes the
/// favorites their removal and their `sync_log` entries.
async fn delete_favoritable(db: &DbPool, target: FavoriteTarget, target_id: &str) {
    match target {
        FavoriteTarget::Issue => {
            let number: i32 = db_fetch_scalar!(
                db,
                i32,
                "SELECT number FROM issues WHERE issue_id = $1",
                target_id
            )
            .expect("read the issue's team-scoped number, which is how it is deleted");
            trakkt_auth::issue_service::delete_issue(db, WORKSPACE, TEAM_KEY, number, None)
                .await
                .expect("delete the pinned issue");
        }
        FavoriteTarget::Project => {
            trakkt_auth::project_service::delete_project(db, target_id, None)
                .await
                .expect("delete the pinned project");
        }
        FavoriteTarget::Team => {
            trakkt_auth::team_service::delete_team(db, target_id, WORKSPACE, None, None, None)
                .await
                .expect("delete the pinned team");
        }
        FavoriteTarget::View => {
            trakkt_auth::view_service::delete_view(db, target_id, WORKSPACE, None)
                .await
                .expect("delete the pinned view");
        }
    }
}

/// A distinct 2-5 character uppercase team key per label.
fn team_key_for(label: &str) -> &'static str {
    match label {
        "doomed" => "DOOM",
        "survivor" => "SURV",
        other => panic!("no team key allocated for {other:?}"),
    }
}

dual_backend_test! {
    /// Deleting a favorited entity leaves no favorite behind — for *every* type
    /// a favorite can name.
    ///
    /// # Why this test is shaped like this
    ///
    /// `favorites.target_id` carries no foreign key, so nothing in the schema
    /// removes these rows; each parent's delete path has to, and "each parent"
    /// is a set that grows. A test naming one type would have passed throughout
    /// the bug it exists to catch — before TRA-10025 exactly one of the four
    /// delete paths removed favorites (`delete_team`, and even that wrote no
    /// `sync_log` entry), so a projects-only test and a teams-only test would
    /// have disagreed about whether the codebase was correct.
    ///
    /// So the loop is over [`FavoriteTarget::ALL`] and the dispatch is an
    /// exhaustive `match` in [`create_favoritable`] and [`delete_favoritable`].
    /// Adding a variant to `FavoriteTarget` does not compile until both arms are
    /// written, and the arm has to name a real service function, because
    /// everything asserted below is asserted after that function has run. That
    /// is the mechanism: not a comment asking the next person to remember, but
    /// a build failure telling them what is missing.
    ///
    /// Three things are checked per type, and each kills a different wrong fix:
    ///
    /// 1. no favorite still names the deleted target — the defect itself;
    /// 2. a survivor of the same type keeps its favorites — so "delete
    ///    everything" cannot pass;
    /// 3. one FAVORITE `delete` entry per removed row, scoped to that row's own
    ///    owner — so a server-side delete cannot go unannounced (the row would
    ///    sit in the owner's IndexedDB through every reconnect, which is
    ///    TRA-9971/TRA-9957), and cannot be announced to the wrong people (a
    ///    favorite is private; `SyncAudience::User` is what keeps it that way).
    async fn every_favorite_target_is_deleted_with_its_target(db) {
        seed_tenancy(db).await;
        seed_user(db, PINNING_USER, "dialect-pinner@example.test")
            .await
            .expect("seed the second user who pins the same targets");
        db_execute!(
            db,
            "INSERT INTO workspace_users (workspace_id, user_id) VALUES ($1, $2)",
            WORKSPACE,
            PINNING_USER
        )
        .expect("make the second pinner a member, as add_favorite's callers are");

        for target in FavoriteTarget::ALL {
            let target = *target;

            let doomed = create_favoritable(db, target, "doomed").await;
            let survivor = create_favoritable(db, target, "survivor").await;

            // Two owners on the doomed target: one entry that happens to name
            // the right user is indistinguishable from a per-row scoping until
            // there are two rows with two different owners.
            let doomed_by_owner = pin(db, USER, target, &doomed).await;
            let doomed_by_pinner = pin(db, PINNING_USER, target, &doomed).await;
            let survivor_fav = pin(db, USER, target, &survivor).await;

            let watermark = sync_watermark(db).await;

            delete_favoritable(db, target, &doomed).await;

            assert_eq!(
                favorites_naming(db, target, &doomed).await,
                0,
                "deleting the {target} left a favorite pointing at {doomed}. The row \
                 is cached and `sync_bootstrap` streams it, so it comes back after \
                 every SyncReset — the server still has it. `{target}` needs an arm \
                 in the parent's delete path calling \
                 `favorite_service::doomed_favorites_tx`."
            );

            assert_eq!(
                favorites_naming(db, target, &survivor).await,
                1,
                "the surviving {target} {survivor} lost its favorite {survivor_fav}. \
                 The cascade must remove the favorites naming the deleted row and no \
                 others; without this the assertion above would pass against \
                 `DELETE FROM favorites`."
            );

            let mut expected = vec![
                (doomed_by_owner.clone(), "delete".to_string(), Some(USER.to_string())),
                (doomed_by_pinner.clone(), "delete".to_string(), Some(PINNING_USER.to_string())),
            ];
            expected.sort();

            assert_eq!(
                favorite_entries_above(db, watermark).await,
                expected,
                "deleting the {target} must write one FAVORITE delete entry per \
                 removed row, each scoped to that row's own owner. No entry leaves \
                 the favorite in that owner's IndexedDB forever with no later delta \
                 able to evict it. A NULL visibility_user_id publishes who pinned \
                 what to the whole workspace, which is the leak \
                 `SyncAudience::User` exists to prevent."
            );
        }
    }
}

dual_backend_test! {
    /// Deleting a team takes the favorites of the views it cascades away, not
    /// just the favorite of the team itself.
    ///
    /// This is the second-order case, and it is the one a per-type fix misses.
    /// `views.team_id` is `ON DELETE CASCADE` in both dialects, so `DELETE FROM
    /// teams` destroys every view scoped to that team without `delete_view` ever
    /// running — so whatever `delete_view` does about favorites is never reached,
    /// and a favorite pinning such a view is stranded exactly as if the view had
    /// been deleted directly.
    ///
    /// `every_favorite_target_is_deleted_with_its_target` cannot catch this: its
    /// View case deliberately uses a workspace-level view so that the two
    /// cascades stay separable. This is the test for the other half.
    async fn deleting_a_team_unpins_the_views_it_cascades_away(db) {
        seed_tenancy(db).await;

        let doomed_team = trakkt_auth::team_service::create_team(
            db,
            &trakkt_auth::team_service::CreateTeamParams {
                workspace_id: WORKSPACE,
                name: "doomed",
                key: team_key_for("doomed"),
                description: None,
                icon: None,
                creator_id: None,
            },
            None,
        )
        .await
        .expect("create the team whose views the delete must cascade")
        .team_id;

        let scoped_view = trakkt_auth::view_service::create_view(
            db,
            &trakkt_auth::view_service::CreateViewParams {
                workspace_id: WORKSPACE,
                user_id: USER,
                name: "scoped to the doomed team",
                icon: None,
                filters: "{}",
                display_options: "{}",
                is_shared: true,
                team_id: Some(&doomed_team),
                position: 0,
            },
            None,
        )
        .await
        .expect("create the team-scoped view the team delete cascades away")
        .view_id;

        // A workspace-level view, which the team delete must leave alone —
        // otherwise "unpinned the right view" and "unpinned every view" are the
        // same result.
        let workspace_view = trakkt_auth::view_service::create_view(
            db,
            &trakkt_auth::view_service::CreateViewParams {
                workspace_id: WORKSPACE,
                user_id: USER,
                name: "not scoped to any team",
                icon: None,
                filters: "{}",
                display_options: "{}",
                is_shared: true,
                team_id: None,
                position: 0,
            },
            None,
        )
        .await
        .expect("create the workspace-level view the team delete must not touch")
        .view_id;

        let scoped_fav = pin(db, USER, FavoriteTarget::View, &scoped_view).await;
        pin(db, USER, FavoriteTarget::View, &workspace_view).await;

        let watermark = sync_watermark(db).await;

        trakkt_auth::team_service::delete_team(db, &doomed_team, WORKSPACE, None, None, None)
            .await
            .expect("delete the team the view is scoped to");

        // The premise: the view really is gone, cascaded by the schema.
        assert_eq!(
            db_fetch_scalar!(db, i64, "SELECT COUNT(*) FROM views WHERE view_id = $1", &scoped_view)
                .expect("read the cascaded view back"),
            0,
            "the team-scoped view must be gone — if it is not, this test is not \
             exercising the cascade it claims to and every assertion below is \
             vacuous"
        );

        assert_eq!(
            favorites_naming(db, FavoriteTarget::View, &scoped_view).await,
            0,
            "the favorite pinning the cascaded view {scoped_view} survived its \
             view. `delete_view` never ran — `DELETE FROM teams` took the view \
             through `views.team_id ON DELETE CASCADE` — so `delete_team` is what \
             owes this favorite its removal."
        );

        assert_eq!(
            favorites_naming(db, FavoriteTarget::View, &workspace_view).await,
            1,
            "the workspace-level view {workspace_view} is not scoped to the deleted \
             team, so its favorite must survive. Without this the assertion above \
             would pass against a cascade that unpinned every view in the workspace."
        );

        assert!(
            favorite_entries_above(db, watermark).await.contains(&(
                scoped_fav.clone(),
                "delete".to_string(),
                Some(USER.to_string())
            )),
            "the cascaded view's favorite needs a FAVORITE delete entry scoped to \
             its owner, or it stays in their IndexedDB through every reconnect \
             while the server no longer has it"
        );
    }
}

dual_backend_test! {
    /// A FAVORITE entry that cannot be written rolls the whole delete back.
    ///
    /// The favorites are removed inside the caller's transaction, so the rows and
    /// the entries that evict them from their owners' caches commit together or
    /// not at all. If they could come apart, the favorite would be gone from the
    /// server and still in the owner's IndexedDB, with no later delta able to
    /// repair it — which is the whole defect, one table over.
    ///
    /// Narrowed with `reject_sync_log_inserts_of_type` rather than the blanket
    /// trigger: `delete_project` writes a PROJECT entry, then one per cascaded
    /// member, milestone and update, and only then the FAVORITE entries. A
    /// blanket trigger would abort the PROJECT entry and the assertion would pass
    /// without the code under test ever being reached.
    async fn a_rejected_favorite_entry_rolls_the_project_delete_back(db) {
        seed_tenancy(db).await;

        let project = create_favoritable(db, FavoriteTarget::Project, "doomed").await;
        let favorite = pin(db, USER, FavoriteTarget::Project, &project).await;

        reject_sync_log_inserts_of_type(db, entity_types::FAVORITE).await;

        let err = trakkt_auth::project_service::delete_project(db, &project, None)
            .await
            .expect_err("the delete must fail when its FAVORITE entry cannot be written");

        clear_sync_log_rejection(db).await;

        assert!(
            err.to_string().contains("sync_log insert rejected"),
            "the delete must fail for the reason the trigger gives, not some other \
             error that would make this test pass for the wrong reason: {err}"
        );

        assert_eq!(
            favorites_naming(db, FavoriteTarget::Project, &project).await,
            1,
            "the favorite {favorite} must be back — a favorite removed without the \
             entry that announces it is exactly the state this transaction exists \
             to make unreachable"
        );

        assert_eq!(
            db_fetch_scalar!(
                db,
                i64,
                "SELECT COUNT(*) FROM projects WHERE project_id = $1",
                &project
            )
            .expect("read the project back"),
            1,
            "the project must be back too: the favorites are removed on the same \
             transaction, so a rollback that spared them and not the project would \
             mean they are not"
        );
    }
}

// MCP refresh renewal must apply the same atomic guards on both SQL dialects.
dual_backend_test! {
    async fn mcp_refresh_renewal_preserves_grant_state(db) {
        use chrono::{DateTime, Duration, Timelike, Utc};
        use trakkt_auth::token_service::{self, DeviceInfo};

        seed_user(db, USER, "refresh-dialect@example.test")
            .await.expect("seed refresh grant owner");
        let device = DeviceInfo {
            user_agent: None, ip_address: None, country_code: None, oauth_client_id: None,
        };
        let raw = "dialect-refresh-grant";
        let now = Utc::now().with_nanosecond(0).expect("normalize seed precision for both databases");
        let original = now + Duration::hours(1);
        let token_id = token_service::store_refresh_token(
            db, USER, &token_service::hash_refresh_token(raw), original, &device, "refresh-family",
        ).await.expect("store existing unexpired grant");
        let read_expiry = "SELECT expires_at FROM refresh_tokens WHERE token_id = $1";
        let before = Utc::now();
        assert!(token_service::renew_mcp_refresh_token(db, &token_id)
            .await.expect("renew current grant"));
        let expiry: DateTime<Utc> = db_fetch_scalar!(db, DateTime<Utc>, read_expiry, &token_id)
            .expect("read renewed expiry");
        let ttl = Duration::days(trakkt_core::constants::get().jwt.refresh_token_expire_days);
        assert!(expiry >= before + ttl && expiry <= Utc::now() + ttl);
        assert!(expiry > original);

        // A request that observes a newer renewal must not overwrite it with a
        // shorter deadline. This is the same row predicate used under concurrency.
        let newer = now + ttl + Duration::days(1);
        db_execute!(db, "UPDATE refresh_tokens SET expires_at = $2 WHERE token_id = $1", &token_id, &newer)
            .expect("simulate a renewal committed by another request");
        assert!(token_service::renew_mcp_refresh_token(db, &token_id)
            .await.expect("renew after concurrent request"));
        assert_eq!(db_fetch_scalar!(db, DateTime<Utc>, read_expiry, &token_id)
            .expect("read monotonic expiry"), newer);

        token_service::revoke_refresh_token(db, &token_id).await.expect("revoke before renewal persists");
        assert!(!token_service::renew_mcp_refresh_token(db, &token_id)
            .await.expect("reject concurrently revoked grant"));
        assert_eq!(db_fetch_scalar!(db, DateTime<Utc>, read_expiry, &token_id)
            .expect("read revoked expiry"), newer);
        assert!(!db_fetch_scalar!(db, bool,
            "SELECT is_active FROM refresh_tokens WHERE token_id = $1", &token_id)
            .expect("read revoked grant state"));
        assert!(!token_service::renew_mcp_refresh_token(db, "unknown-token")
            .await.expect("reject unknown grant"));

        let expired = now - Duration::seconds(1);
        let expired_id = token_service::store_refresh_token(
            db, USER, "expired-dialect-hash", expired, &device, "expired-family",
        ).await.expect("store expired grant");
        assert!(!token_service::renew_mcp_refresh_token(db, &expired_id)
            .await.expect("reject inactive grant"));
        assert_eq!(db_fetch_scalar!(db, DateTime<Utc>, read_expiry, &expired_id)
            .expect("read expired deadline"), expired);

        // Browser rotation still replaces the old grant and creates a distinct
        // token. MCP grace use must never extend the replaced grant's lifetime.
        let browser_id = token_service::store_refresh_token(
            db, USER, &token_service::hash_refresh_token("browser-old"), original, &device, "browser-family",
        ).await.expect("store browser session");
        let rotated_id = token_service::rotate_refresh_token(
            db, &browser_id, USER, "browser-family", "browser-new-hash", newer, &device,
        ).await.expect("rotate browser session");
        assert_ne!(rotated_id, browser_id);
        assert_eq!(db_fetch_scalar!(db, DateTime<Utc>, read_expiry, &browser_id)
            .expect("read browser expiry after rotation"), original);
        assert!(token_service::renew_mcp_refresh_token(db, &browser_id)
            .await.expect("accept replaced grant during grace"));
        assert_eq!(db_fetch_scalar!(db, DateTime<Utc>, read_expiry, &browser_id)
            .expect("read unchanged grace expiry"), original);
        let past_grace = now - Duration::seconds(
            trakkt_core::constants::get().jwt.refresh_token_grace_period_seconds + 5,
        );
        db_execute!(db, "UPDATE refresh_tokens SET replaced_at = $2 WHERE token_id = $1", &browser_id, &past_grace)
            .expect("simulate passage beyond rotation grace");
        assert!(!token_service::renew_mcp_refresh_token(db, &browser_id)
            .await.expect("reject replaced grant after grace"));
        assert_eq!(db_fetch_scalar!(db, DateTime<Utc>, read_expiry, &browser_id)
            .expect("read unchanged replaced expiry"), original);
        assert!(matches!(
            token_service::verify_refresh_token(db, "browser-old").await
                .expect("verify browser reuse after grace"),
            token_service::RefreshTokenVerifyResult::TheftDetected { .. }
        ));
        assert!(!token_service::renew_mcp_refresh_token(db, &rotated_id)
            .await.expect("reject family revoked by theft detection"));
    }
}

// TRA-10095: the shared expiry comparisons must read text timestamps
// chronologically. SQLite stores them as TEXT, and a chrono-bound value
// ("2026-12-04T22:48:09.581119+00:00" — observed) sorts after
// `datetime('now')` ("2026-12-04 23:48:09") on the separator alone,
// because 'T' > ' '. A lexicographic compare therefore lets every same-day
// expiry pass; these bodies assert the chronological comparison did not.
dual_backend_test! {
    /// Shared token expiry is decided chronologically on both dialects, in
    /// both timestamp storage formats, without changing grace, theft or
    /// session-list behaviour.
    async fn shared_token_expiry_is_chronological_on_both_dialects(db) {
        use chrono::{DateTime, Duration, Timelike, Utc};
        use trakkt_auth::token_service::{self, DeviceInfo, RefreshTokenVerifyResult};

        seed_user(db, USER, "expiry-dialect@example.test")
            .await
            .expect("seed the token expiry test user");
        let device = DeviceInfo {
            user_agent: None, ip_address: None, country_code: None, oauth_client_id: None,
        };
        // Whole seconds: the stored value is read back with exact equality
        // below, so the seed is normalized the same way the MCP renewal test
        // above normalizes it.
        let now = Utc::now().with_nanosecond(0).expect("normalize seed precision for both databases");

        // --- verify_refresh_token, chrono-bound storage (the primary defect)
        let chrono_past = token_service::store_refresh_token(
            db, USER, &token_service::hash_refresh_token("chrono-past"),
            now - Duration::hours(1), &device, "chrono-past-family",
        ).await.expect("store a grant that expired an hour ago");
        let chrono_second_past = token_service::store_refresh_token(
            db, USER, &token_service::hash_refresh_token("chrono-second-past"),
            now - Duration::seconds(1), &device, "chrono-second-past-family",
        ).await.expect("store a grant that expired one second ago");

        // The regression premise, observed rather than assumed: sqlx binds a
        // chrono DateTime<Utc> as RFC3339 TEXT whose 'T' separator is what
        // makes a lexicographic compare wrong. If a sqlx update ever changes
        // this encoding, this assertion says so instead of the suite going
        // quietly vacuous. Postgres stores timestamptz, so there is no text
        // to inspect there.
        if !db.is_postgres() {
            let raw: String = db_fetch_scalar!(
                db, String,
                "SELECT expires_at FROM refresh_tokens WHERE token_id = $1",
                &chrono_past
            ).expect("read the raw stored expiry text");
            assert!(
                raw.contains('T'),
                "the chrono-bound expiry must still be stored RFC3339-style on \
                 SQLite or this test no longer exercises the separator defect: {raw}"
            );
        }

        assert!(
            matches!(
                token_service::verify_refresh_token(db, "chrono-past").await
                    .expect("verify the same-day expired grant"),
                RefreshTokenVerifyResult::Invalid
            ),
            "a grant that expired an hour ago must not verify"
        );
        assert!(
            matches!(
                token_service::verify_refresh_token(db, "chrono-second-past").await
                    .expect("verify the one-second-expired grant"),
                RefreshTokenVerifyResult::Invalid
            ),
            "a grant that expired one second ago must not verify"
        );
        // Rejection leaves the row untouched: no rotation, no revival, and the
        // stored deadline is still what was stored.
        let replaced: Option<DateTime<Utc>> = db_fetch_scalar!(
            db, Option<DateTime<Utc>>,
            "SELECT replaced_at FROM refresh_tokens WHERE token_id = $1",
            &chrono_past
        ).expect("read replaced_at after the rejected verify");
        assert!(replaced.is_none(), "a rejected verify must not replace or rotate the grant");
        let stored: DateTime<Utc> = db_fetch_scalar!(
            db, DateTime<Utc>,
            "SELECT expires_at FROM refresh_tokens WHERE token_id = $1",
            &chrono_past
        ).expect("read expires_at after the rejected verify");
        assert_eq!(
            stored, now - Duration::hours(1),
            "a rejected verify must not touch the stored expiry"
        );
        let second_past_stored: DateTime<Utc> = db_fetch_scalar!(
            db, DateTime<Utc>,
            "SELECT expires_at FROM refresh_tokens WHERE token_id = $1",
            &chrono_second_past
        ).expect("read the one-second-past expiry after the rejected verify");
        assert_eq!(
            second_past_stored, now - Duration::seconds(1),
            "the one-second-past rejection must also leave the stored expiry untouched"
        );

        // Same-day future expiry verifies, with the user data intact.
        let chrono_future = token_service::store_refresh_token(
            db, USER, &token_service::hash_refresh_token("chrono-future"),
            now + Duration::hours(1), &device, "chrono-future-family",
        ).await.expect("store a grant that expires an hour from now");
        match token_service::verify_refresh_token(db, "chrono-future").await
            .expect("verify the same-day unexpired grant")
        {
            RefreshTokenVerifyResult::Valid(data) => {
                assert_eq!(data.user_id, USER, "the verified user data must carry the owner");
                assert_eq!(data.email, "expiry-dialect@example.test", "the verified user data must carry the email");
                assert_eq!(data.token_id, chrono_future, "the verified user data must carry the stored token");
                assert_eq!(data.family_id, "chrono-future-family", "the verified user data must carry the family");
                assert_eq!(data.roles, vec!["user".to_string()], "a user without stored roles falls back to the default role");
            }
            _ => panic!("a grant that expires an hour from now must verify as Valid"),
        }
        let last_used: Option<DateTime<Utc>> = db_fetch_scalar!(
            db, Option<DateTime<Utc>>,
            "SELECT last_used FROM refresh_tokens WHERE token_id = $1",
            &chrono_future
        ).expect("read last_used after the accepted verify");
        assert!(last_used.is_some(), "an accepted verify must stamp last_used");

        // --- verify_refresh_token, SQL-created storage: the same comparison
        // must read the database's own timestamp format chronologically too.
        let (past_expr, future_expr) = if db.is_postgres() {
            ("NOW() - INTERVAL '1 hour'", "NOW() + INTERVAL '1 hour'")
        } else {
            ("datetime('now', '-1 hour')", "datetime('now', '+1 hour')")
        };
        for (raw_token, past) in [("sql-created-past", true), ("sql-created-future", false)] {
            db_execute!(
                db,
                &format!(
                    "INSERT INTO refresh_tokens \
                     (token_id, user_id, token_hash, expires_at, family_id) \
                     VALUES ($1, $2, $3, {expr}, $4)",
                    expr = if past { past_expr } else { future_expr }
                ),
                raw_token, USER, &token_service::hash_refresh_token(raw_token),
                &format!("{raw_token}-family")
            ).expect("insert a grant whose expiry the database itself rendered");
            let before: DateTime<Utc> = db_fetch_scalar!(
                db, DateTime<Utc>,
                "SELECT expires_at FROM refresh_tokens WHERE token_id = $1",
                &raw_token
            ).expect("read the SQL-created expiry");
            let result = token_service::verify_refresh_token(db, raw_token).await
                .expect("verify the SQL-created grant");
            if past {
                assert!(
                    matches!(result, RefreshTokenVerifyResult::Invalid),
                    "a grant the database itself aged past must not verify"
                );
                let after: DateTime<Utc> = db_fetch_scalar!(
                    db, DateTime<Utc>,
                    "SELECT expires_at FROM refresh_tokens WHERE token_id = $1",
                    &raw_token
                ).expect("read the SQL-created expiry after the rejected verify");
                assert_eq!(after, before, "a rejected verify must not touch the SQL-created expiry");
            } else {
                assert!(
                    matches!(result, RefreshTokenVerifyResult::Valid(_)),
                    "a grant the database itself aged into the future must verify"
                );
            }
        }

        // --- grace and theft are unchanged by the new comparison: a replaced
        // grant still verifies inside the window and reuses past it.
        let grace_grant = token_service::store_refresh_token(
            db, USER, &token_service::hash_refresh_token("grace-grant"),
            now + Duration::hours(1), &device, "grace-family",
        ).await.expect("store the grant that will be replaced");
        let successor = token_service::store_refresh_token(
            db, USER, &token_service::hash_refresh_token("grace-successor"),
            now + Duration::hours(1), &device, "grace-family",
        ).await.expect("store the replacement grant");
        db_execute!(
            db,
            "UPDATE refresh_tokens SET replaced_at = $2 WHERE token_id = $1",
            &grace_grant, &now
        ).expect("mark the grant replaced within grace");
        assert!(
            matches!(
                token_service::verify_refresh_token(db, "grace-grant").await
                    .expect("verify the replaced grant inside grace"),
                RefreshTokenVerifyResult::GracePeriod(_)
            ),
            "a replaced grant used within the grace period must still verify"
        );
        let past_grace = now - Duration::seconds(
            trakkt_core::constants::get().jwt.refresh_token_grace_period_seconds + 1,
        );
        db_execute!(
            db,
            "UPDATE refresh_tokens SET replaced_at = $2 WHERE token_id = $1",
            &grace_grant, &past_grace
        ).expect("age the replacement beyond the grace period");
        assert!(
            matches!(
                token_service::verify_refresh_token(db, "grace-grant").await
                    .expect("verify the replaced grant after grace"),
                RefreshTokenVerifyResult::TheftDetected { .. }
            ),
            "reuse after the grace period must be reported as theft"
        );
        let successor_active: bool = db_fetch_scalar!(
            db, bool,
            "SELECT is_active FROM refresh_tokens WHERE token_id = $1",
            &successor
        ).expect("read the successor grant after theft detection");
        assert!(!successor_active, "theft detection must revoke the whole family");

        // --- get_user_sessions: a same-day expired grant must not be listed.
        // A separate user keeps the expectation independent of the grants the
        // comparison checks above leave behind.
        let sessions_user = "usr_dialect_sessions";
        seed_user(db, sessions_user, "sessions-dialect@example.test")
            .await
            .expect("seed the session-list user");
        let expired_session = token_service::store_refresh_token(
            db, sessions_user, &token_service::hash_refresh_token("expired-session"),
            now - Duration::minutes(5), &device, "expired-session-family",
        ).await.expect("store the expired session grant");
        let live_session = token_service::store_refresh_token(
            db, sessions_user, &token_service::hash_refresh_token("live-session"),
            now + Duration::hours(1), &device, "live-session-family",
        ).await.expect("store the live session grant");
        let sessions = token_service::get_user_sessions(db, sessions_user).await
            .expect("list the sessions");
        let listed: Vec<&str> = sessions.iter().map(|s| s.token_id.as_str()).collect();
        assert!(
            !listed.contains(&expired_session.as_str()),
            "a same-day expired grant must not appear in the session list"
        );
        assert!(
            listed.contains(&live_session.as_str()),
            "an unexpired grant must appear in the session list"
        );

        // --- verify_verification_token reads the same text format: the token
        // row is created through the real service (bcrypt hash, chrono-bound
        // expiry); only the expiry is aged, with the database's own timestamp.
        let raw_expired = token_service::create_verification_token(
            db, "aged-verify@example.test", "email_verification",
        ).await.expect("create a verification token to age");
        db_execute!(
            db,
            &format!(
                "UPDATE verification_tokens SET expires_at = {past_expr} WHERE email = $1"
            ),
            "aged-verify@example.test"
        ).expect("age the verification token to a same-day past expiry");
        assert_eq!(
            token_service::verify_verification_token(db, &raw_expired, "email_verification").await
                .expect("verify the expired verification token"),
            None,
            "an expired verification token must not verify"
        );
        let used: bool = db_fetch_scalar!(
            db, bool,
            "SELECT used FROM verification_tokens WHERE email = $1",
            "aged-verify@example.test"
        ).expect("read the aged token's used flag");
        assert!(!used, "a rejected verification must not consume the token");

        let raw_live = token_service::create_verification_token(
            db, "live-verify@example.test", "email_verification",
        ).await.expect("create an unexpired verification token");
        assert_eq!(
            token_service::verify_verification_token(db, &raw_live, "email_verification").await
                .expect("verify the unexpired verification token"),
            Some("live-verify@example.test".to_string()),
            "an unexpired verification token must verify and return its email"
        );
    }
}

// ─── Issue list ordering (TRA-10113) ─────────────────────────────────────────

/// One fixture issue for the list-ordering tests: every column any sort looks
/// at. Timestamps are UTC text in a fixed-width form, so comparing them as
/// strings *in this oracle* is chronological; the code under test compares them
/// as typed values on Postgres and normalised through `datetime()` on SQLite.
struct ListFx {
    id: &'static str,
    team_id: &'static str,
    number: i32,
    created: &'static str,
    updated: &'static str,
    priority: i32,
}

/// Two teams with the same numbers, timestamps and priorities, and hand-picked
/// issue ids whose order differs between a locale collation and `"C"` ("B-1" <
/// "a-1" bytewise, the reverse under `en_US`). Every sort falls through to
/// `issue_id` on ties, so that collation is what the bytewise assertions
/// exercise: dropping `COLLATE "C"` from `i.issue_id` makes them fail. The
/// `number` sort's next tie-break is the team *id* (a UUID, immutable; see
/// `issue_list_number_walk_is_exact_across_a_team_rename`), which is why the
/// team keys are no longer part of any ordering. Timestamps are distinct and
/// shuffled against `number`, and two pairs sit an hour apart across the US
/// fall-back instant (2026-11-01 06:00 UTC) so that, rendered in
/// `America/New_York`, they read `01:30-04` and `01:30-05`: equal as clock
/// text, ordered only as instants.
fn list_fixtures() -> Vec<ListFx> {
    const SHAPE: [(i32, &str, &str, i32); 4] = [
        (1, "2026-11-01 05:30:00+00:00", "2026-08-02 00:00:00+00:00", 3),
        (2, "2026-07-01 00:00:00+00:00", "2026-11-01 05:30:00+00:00", 0),
        (3, "2026-11-01 06:30:00+00:00", "2026-08-01 00:00:00+00:00", 3),
        (4, "2026-07-02 00:00:00+00:00", "2026-11-01 06:30:00+00:00", 0),
    ];
    const TEAMS: [(&str, [&str; 4]); 2] = [
        (TEAM, ["a-1", "B-1", "_x", "b-2"]),
        ("team_aa", ["A-9", "c-1", "Z-1", "_y"]),
    ];
    let mut out = Vec::new();
    for (team_id, ids) in TEAMS {
        for ((number, created, updated, priority), id) in SHAPE.iter().zip(ids) {
            out.push(ListFx {
                id,
                team_id,
                number: *number,
                created,
                updated,
                priority: *priority,
            });
        }
    }
    out
}

async fn seed_list_fixtures(db: &DbPool, fixtures: &[ListFx]) {
    seed_tenancy(db).await;
    seed_team(db, "team_aa", WORKSPACE, "aa")
        .await
        .expect("seed a second team with its own issue numbers");
    let status_id: String = db_fetch_scalar!(
        db,
        String,
        "SELECT status_id FROM statuses WHERE workspace_id = $1 ORDER BY status_id LIMIT 1",
        WORKSPACE
    )
    .expect("read a status id the raw issue rows can reference");

    let is_pg = db.is_postgres();
    let ts = |n: u8| {
        if is_pg {
            format!("CAST(${n} AS TIMESTAMPTZ)")
        } else {
            format!("${n}")
        }
    };
    let (c, u) = (ts(7), ts(8));
    let insert = format!(
        "INSERT INTO issues (issue_id, workspace_id, team_id, number, title, status_id, \
         priority, creator_id, created_at, updated_at) \
         VALUES ($1, $2, $3, CAST($4 AS INTEGER), $5, $6, CAST($9 AS INTEGER), $10, {c}, {u})"
    );
    for f in fixtures {
        db_execute!(
            db,
            &insert,
            f.id,
            WORKSPACE,
            f.team_id,
            &f.number.to_string(),
            format!("tie {}", f.id),
            &status_id,
            f.created,
            f.updated,
            &f.priority.to_string(),
            USER
        )
        .expect("insert an issue with hand-picked tie-break keys");
    }
}

/// The order `sort` must produce, computed here from the fixture values alone
/// (bytewise strings, UTC text), independently of any SQL.
fn expected_order(
    fixtures: &[ListFx],
    field: trakkt_auth::issue_service::IssueSortField,
    dir: trakkt_auth::issue_service::SortDir,
    keep: impl Fn(&ListFx) -> bool,
) -> Vec<&'static str> {
    use std::cmp::Ordering;
    use trakkt_auth::issue_service::{IssueSortField as F, SortDir};
    let mut rows: Vec<&ListFx> = fixtures.iter().filter(|f| keep(f)).collect();
    let d = |o: Ordering| if dir == SortDir::Desc { o.reverse() } else { o };
    let rank = |p: i32| if p == 0 { 5 } else { p };
    rows.sort_by(|a, b| match field {
        F::Priority => d(rank(a.priority).cmp(&rank(b.priority)))
            .then(b.created.cmp(a.created))
            .then(b.number.cmp(&a.number))
            .then(a.id.cmp(b.id)),
        F::CreatedAt => d(a.created.cmp(b.created))
            .then(d(a.number.cmp(&b.number)))
            .then(a.id.cmp(b.id)),
        F::UpdatedAt => d(a.updated.cmp(b.updated))
            .then(d(a.number.cmp(&b.number)))
            .then(a.id.cmp(b.id)),
        F::Number => d(a.number.cmp(&b.number))
            .then(a.team_id.cmp(b.team_id))
            .then(a.id.cmp(b.id)),
    });
    rows.into_iter().map(|f| f.id).collect()
}

/// Walk `sort` to the end in pages of `limit`, returning the ids in order.
async fn walk_list(
    db: &DbPool,
    sort: trakkt_auth::issue_service::IssueSort,
    clauses: &[trakkt_types::api::FilterClause],
    limit: i64,
    expect_total: i64,
) -> Vec<String> {
    use trakkt_auth::issue_service::{list_issues_page, IssuePageRequest, IssueSortKey, IssueWalk};
    let filters = trakkt_types::models::IssueFilters::default();
    let mut ids = Vec::new();
    let mut resume: Option<(IssueSortKey, String, i64, i64)> = None;
    loop {
        let page = list_issues_page(
            db,
            &IssuePageRequest {
                workspace_id: WORKSPACE,
                team_id: None,
                filters: &filters,
                clauses,
                sort,
                resume: resume.as_ref().map(|(after, snapshot_at, total, served)| IssueWalk {
                    after,
                    snapshot_at,
                    total: *total,
                    served: *served,
                }),
                limit,
            },
        )
        .await
        .expect("read one page");
        assert_eq!(page.total, expect_total, "total is counted once and carried");
        assert!(
            page.issues.iter().all(|r| r.description.is_none()),
            "the list path must not load descriptions"
        );
        if let Some(last) = page.issues.last() {
            resume = Some((
                IssueSortKey::from(last),
                page.snapshot_at.clone(),
                page.total,
                page.served_count,
            ));
        }
        ids.extend(page.issues.into_iter().map(|r| r.issue_id));
        if !page.has_more {
            return ids;
        }
    }
}

/// Every sort and direction, one-shot and in pages of 3, with and without a
/// composable clause, must equal the independently computed order.
async fn assert_list_orders(db: &DbPool, fixtures: &[ListFx]) {
    use trakkt_auth::issue_service::{IssueSort, IssueSortField, SortDir};
    let priority_3 = [trakkt_types::api::FilterClause {
        field: "priority".to_string(),
        operator: "any_of".to_string(),
        values: vec!["3".to_string()],
    }];
    for field in [
        IssueSortField::Priority,
        IssueSortField::CreatedAt,
        IssueSortField::UpdatedAt,
        IssueSortField::Number,
    ] {
        for dir in [SortDir::Asc, SortDir::Desc] {
            let sort = IssueSort { field, dir };
            for (clauses, keep_n3) in [(&[][..], false), (&priority_3[..], true)] {
                let expected = expected_order(fixtures, field, dir, |f| !keep_n3 || f.priority == 3);
                for limit in [100, 3] {
                    let got = walk_list(db, sort, clauses, limit, expected.len() as i64).await;
                    assert_eq!(
                        got, expected,
                        "{field:?} {dir:?} clauses={keep_n3} limit={limit} disagrees with the independent order"
                    );
                }
            }
        }
    }
}

dual_backend_test! {
    /// `list_issues_page` pages by keyset: the "strictly after the last row"
    /// predicate and the `ORDER BY` are generated from one column list, with
    /// `COLLATE "C"` string tie-breaks and typed timestamps on Postgres. Every
    /// sort and direction, one-shot and in pages of 3, with and without a
    /// clause, must equal the order computed independently from the fixtures —
    /// so a wrong collation, a dropped tie-break or a keyset that disagrees
    /// with the `ORDER BY` each fail here.
    ///
    /// On Postgres the throwaway database's default collation must not be "C"
    /// or "POSIX": under those the `COLLATE "C"` tie-breaks are
    /// indistinguishable from the default and the test could pass without
    /// exercising them.
    async fn issue_list_keyset_paging_reproduces_the_expected_order(db) {
        if db.is_postgres() {
            let collation: String = db_fetch_scalar!(
                db,
                String,
                "SELECT datcollate FROM pg_database WHERE datname = current_database()"
            )
            .expect("read the test database's default collation");
            assert!(
                collation != "C" && collation != "POSIX",
                "the test database collates as {collation}; the COLLATE \"C\" assertions \
                 would pass vacuously"
            );
        }
        let fixtures = list_fixtures();
        seed_list_fixtures(db, &fixtures).await;
        assert_list_orders(db, &fixtures).await;
    }
}

dual_backend_test! {
    /// Timestamps are compared as typed values in the database, whatever the
    /// session renders them as. The session here runs in `America/New_York`,
    /// where the fixtures' fall-back pairs render as `01:30:00-04` and
    /// `01:30:00-05` — equal as clock text, an hour apart as instants — and
    /// the cursor carries that rendered text. The orders must still be the
    /// chronological ones. (SQLite stores no zone; it runs the same checks.)
    async fn issue_list_keyset_is_chronological_in_a_dst_session(db) {
        let fixtures = list_fixtures();
        seed_list_fixtures(db, &fixtures).await;
        if !db.is_postgres() {
            assert_list_orders(db, &fixtures).await;
            return;
        }
        let name: String = db_fetch_scalar!(db, String, "SELECT current_database()")
            .expect("name the throwaway database");
        // sqlx opens every session in UTC, which would hide the problem, so
        // build a pool whose sessions are switched to a DST-observing zone.
        let mut url = url::Url::parse(&trakkt_core::test_helpers::dual_backend::pg_maintenance_url())
            .expect("TEST_DATABASE_URL is a URL");
        url.set_path(&name);
        let ny = DbPool::Postgres(
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(4)
                .after_connect(|conn, _| {
                    Box::pin(async move {
                        sqlx::Executor::execute(conn, "SET TIME ZONE 'America/New_York'").await?;
                        Ok(())
                    })
                })
                .connect(url.as_str())
                .await
                .expect("connect a pool whose sessions run in America/New_York"),
        );
        let zone: String = db_fetch_scalar!(&ny, String, "SHOW timezone")
            .expect("read the session time zone");
        assert_eq!(zone, "America/New_York");

        // The rendering really is the ambiguous one the cursor will carry.
        for (id, expected) in [("a-1", "2026-11-01 01:30:00-04"), ("_x", "2026-11-01 01:30:00-05")] {
            let rendered: String = db_fetch_scalar!(
                &ny,
                String,
                "SELECT CAST(created_at AS TEXT) FROM issues WHERE issue_id = $1",
                id
            )
            .expect("read the rendered timestamp");
            assert_eq!(rendered, expected);
        }

        assert_list_orders(&ny, &fixtures).await;
    }
}

dual_backend_test! {
    /// A `number`-sorted walk stays exact when a team is renamed mid-walk: the
    /// tie-break below `number` is `i.team_id`, which no team edit changes.
    /// (A team *key* can be renamed without touching any issue's `updated_at`,
    /// so ordering by it would move rows inside a walk.)
    async fn issue_list_number_walk_is_exact_across_a_team_rename(db) {
        use trakkt_auth::issue_service::{
            list_issues_page, IssuePageRequest, IssueSort, IssueSortField, IssueSortKey, IssueWalk,
            SortDir,
        };
        let fixtures = list_fixtures();
        seed_list_fixtures(db, &fixtures).await;
        let filters = trakkt_types::models::IssueFilters::default();
        let sort = IssueSort { field: IssueSortField::Number, dir: SortDir::Asc };

        async fn walk(
            db: &DbPool,
            filters: &trakkt_types::models::IssueFilters,
            sort: IssueSort,
            resume: Option<(&IssueSortKey, String, i64, i64)>,
        ) -> trakkt_auth::issue_service::IssuePage {
            list_issues_page(
                db,
                &IssuePageRequest {
                    workspace_id: WORKSPACE,
                    team_id: None,
                    filters,
                    clauses: &[],
                    sort,
                    resume: resume.as_ref().map(|(after, snapshot_at, total, served)| IssueWalk {
                        after,
                        snapshot_at,
                        total: *total,
                        served: *served,
                    }),
                    limit: 3,
                },
            )
            .await
            .expect("read one page")
        }

        let first = walk(db, &filters, sort, None).await;
        let mut served = first.served_count;
        let mut seen: Vec<String> = first.issues.iter().map(|r| r.issue_id.clone()).collect();
        let mut after = IssueSortKey::from(first.issues.last().expect("a full page"));

        // Rename the team whose rows the walk has been serving, to a key that
        // sorts on the other side of the other team.
        trakkt_auth::team_service::update_team(
            db,
            TEAM,
            WORKSPACE,
            None,
            Some("ZZZ".to_string()),
            None,
        )
        .await
        .expect("rename the team mid-walk");

        let mut has_more = first.has_more;
        while has_more {
            let page = walk(
                db,
                &filters,
                sort,
                Some((&after, first.snapshot_at.clone(), first.total, served)),
            )
            .await;
            assert_eq!(page.total, 8, "total is fixed for the walk");
            served = page.served_count;
            seen.extend(page.issues.iter().map(|r| r.issue_id.clone()));
            has_more = page.has_more;
            if let Some(last) = page.issues.last() {
                after = IssueSortKey::from(last);
            }
        }
        let unique: std::collections::HashSet<&String> = seen.iter().collect();
        assert_eq!(seen.len(), 8, "every issue once: {seen:?}");
        assert_eq!(unique.len(), 8);
        assert_eq!(served, 8, "no row repeated");
    }
}

dual_backend_test! {
    /// A cursor is caller input on both backends: the fields the database will
    /// see are validated before they are bound, so a forged cursor is a `400`
    /// rather than a Postgres cast error (`500`) or a silent SQLite
    /// miscomparison. The year-zero case is the one Postgres cannot represent.
    /// Priority and number are bound as plain integers and the write paths
    /// accept any `i32`, so they are deliberately not range-checked: a cursor
    /// this endpoint generated must always be accepted back.
    async fn list_issues_rejects_a_forged_cursor_on_either_backend(db) {
        use base64::Engine;

        let fixtures = list_fixtures();
        seed_list_fixtures(db, &fixtures).await;
        let ctx = trakkt_api::ApiCtx::from_leptos(
            WORKSPACE.to_string(),
            USER.to_string(),
            db,
            None,
            None,
            None,
            "http://localhost:3100",
        );
        let params = || trakkt_types::api::ListIssuesApiParams {
            team_key: None,
            team_id: None,
            status_id: None,
            status_category: None,
            include_closed: None,
            priority: None,
            assignee: None,
            label: None,
            search: None,
            limit: Some(3),
            filters: None,
            cursor: None,
            sort_by: None,
            sort_dir: None,
        };
        let first = trakkt_api::issues::list_issues(&ctx, params())
            .await
            .expect("page 1");
        let cursor = first["next_cursor"].as_str().expect("a next cursor");
        let raw = String::from_utf8(
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(cursor)
                .expect("cursor is base64"),
        )
        .expect("cursor is utf-8");
        let parts: Vec<&str> = raw.split('\u{1e}').collect();
        assert_eq!(parts.len(), 11);

        for (idx, forged) in [
            (0, "v1"),
            (2, "yesterday"),
            (2, "2026-02-30 00:00:00"),
            (3, "2026-13-01 00:00:00"),
            (7, "0000-01-01 00:00:00"),
            (7, "now()"),
            (8, "-1"),
            (9, "-1"),
            (8, "2000000000"),
            (9, "2000000000"),
        ] {
            let mut forged_parts = parts.clone();
            forged_parts[idx] = forged;
            let mut p = params();
            p.cursor = Some(
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(forged_parts.join("\u{1e}")),
            );
            assert!(
                matches!(
                    trakkt_api::issues::list_issues(&ctx, p).await,
                    Err(trakkt_api::ApiError::BadRequest(_))
                ),
                "forged field {idx} = {forged:?} must be a bad request on this backend"
            );
        }
    }
}

    /// The documented contract for a write the walk did not see: a Postgres
    /// transaction that began before page 1 stamps `NOW()` = its start time, so
    /// its write counts as of the walk's start even though it commits mid-walk.
    /// If it moves an already-served issue past the cursor, that issue appears
    /// once more and `served_count` reports it; a stable-key walk over a
    /// mid-walk write stays exactly once.
    ///
    /// Postgres-only (it needs a second connection to the same database, which
    /// an in-memory SQLite database cannot offer), so it is written out rather
    /// than as a `dual_backend_test!` whose SQLite half would assert nothing.
    /// The SQLite same-instant case is covered by
    /// `a_write_stamped_at_the_snapshot_can_repeat_a_served_row`.
    #[tokio::test]
    #[ignore = "requires a live Postgres — see crates/trakkt-core/src/test_helpers/dual_backend.rs"]
    async fn issue_list_walk_contract_for_a_write_already_in_flight() {
        on_postgres(|db| async move {
            in_flight_walk_contract(&db).await
        })
        .await
    }

async fn in_flight_walk_contract(db: &DbPool) {
    use trakkt_auth::issue_service::{
        list_issues_page, IssuePageRequest, IssueSort, IssueSortField, IssueSortKey,
        IssueWalk, SortDir,
    };
    let fixtures = list_fixtures();
    seed_list_fixtures(db, &fixtures).await;
    let filters = trakkt_types::models::IssueFilters::default();

    // A second connection, whose transaction starts before page 1.
    let name: String = db_fetch_scalar!(db, String, "SELECT current_database()")
        .expect("name the throwaway database");
    let mut url = url::Url::parse(&trakkt_core::test_helpers::dual_backend::pg_maintenance_url())
        .expect("TEST_DATABASE_URL is a URL");
    url.set_path(&name);
    let other = sqlx::PgPool::connect(url.as_str())
        .await
        .expect("open the in-flight connection");
    let mut txn = other.begin().await.expect("begin the in-flight transaction");
    sqlx::query("UPDATE issues SET updated_at = NOW() WHERE issue_id = 'A-9'")
        .execute(&mut *txn)
        .await
        .expect("write a served row from the in-flight transaction");

    async fn walk(
        db: &DbPool,
        filters: &trakkt_types::models::IssueFilters,
        sort: IssueSort,
        resume: Option<(&IssueSortKey, String, i64, i64)>,
    ) -> trakkt_auth::issue_service::IssuePage {
        list_issues_page(
            db,
            &IssuePageRequest {
                workspace_id: WORKSPACE,
                team_id: None,
                filters,
                clauses: &[],
                sort,
                resume: resume.as_ref().map(|(after, snapshot_at, total, served)| IssueWalk {
                    after,
                    snapshot_at,
                    total: *total,
                    served: *served,
                }),
                limit: 3,
            },
        )
        .await
        .expect("read one page")
    }

    // Mutable sort, ascending: the row is served on page 1, then the
    // in-flight write (stamped at its transaction start, before the
    // snapshot) commits and moves it past the cursor; the walk counts it as
    // of its start and serves it once more at the end.
    let sort = IssueSort { field: IssueSortField::UpdatedAt, dir: SortDir::Asc };
    let first = walk(db, &filters, sort, None).await;
    assert_eq!(first.total, 8);
    assert!(first.issues.iter().any(|r| r.issue_id == "A-9"));
    txn.commit().await.expect("commit the in-flight transaction");

    let mut seen: Vec<String> = first.issues.iter().map(|r| r.issue_id.clone()).collect();
    let mut after = IssueSortKey::from(first.issues.last().expect("a full page"));
    let mut page = first;
    while page.has_more {
        let next = walk(
            db,
            &filters,
            sort,
            Some((&after, page.snapshot_at.clone(), page.total, page.served_count)),
        )
        .await;
        assert_eq!(next.total, 8, "total is fixed for the walk");
        seen.extend(next.issues.iter().map(|r| r.issue_id.clone()));
        if let Some(last) = next.issues.last() {
            after = IssueSortKey::from(last);
        }
        page = next;
    }
    assert_eq!(page.served_count, 9, "one documented repeat");
    assert_eq!(seen.len(), 9);
    assert_eq!(seen.iter().filter(|id| *id == "A-9").count(), 2);

    // Stable-key sort with the same kind of mid-walk write (a served row
    // stamped now, after page 1): the row cannot move, so exactly once.
    let sort = IssueSort { field: IssueSortField::Number, dir: SortDir::Asc };
    let mut page = walk(db, &filters, sort, None).await;
    let mut seen: Vec<String> = page.issues.iter().map(|r| r.issue_id.clone()).collect();
    let served_first = page.issues[0].issue_id.clone();
    sqlx::query("UPDATE issues SET updated_at = NOW() WHERE issue_id = $1")
        .bind(&served_first)
        .execute(&other)
        .await
        .expect("write a served row mid-walk under the stable sort");
    let mut after = IssueSortKey::from(page.issues.last().expect("a full page"));
    while page.has_more {
        let next = walk(
            db,
            &filters,
            sort,
            Some((&after, page.snapshot_at.clone(), page.total, page.served_count)),
        )
        .await;
        seen.extend(next.issues.iter().map(|r| r.issue_id.clone()));
        if let Some(last) = next.issues.last() {
            after = IssueSortKey::from(last);
        }
        page = next;
    }
    assert_eq!(page.served_count, 8, "stable-key walks are exact");
    assert_eq!(seen.len(), 8);
    other.close().await;
}

dual_backend_test! {
/// A walk is a snapshot by modification time: an issue modified after the
/// first page is stamped after `snapshot_at`, so it is absent from that
/// walk's later pages (and does not disturb `total`), while every other
/// issue is served exactly once; a fresh walk includes it.
async fn issue_list_walk_excludes_rows_modified_after_its_snapshot(db) {
    use trakkt_auth::issue_service::{
        list_issues_page, IssuePageRequest, IssueSort, IssueSortField, IssueSortKey,
        IssueWalk, SortDir,
    };
    let fixtures = list_fixtures();
    seed_list_fixtures(db, &fixtures).await;
    let filters = trakkt_types::models::IssueFilters::default();
    let sort = IssueSort { field: IssueSortField::Number, dir: SortDir::Asc };
    fn request<'a>(
        filters: &'a trakkt_types::models::IssueFilters,
        sort: IssueSort,
        resume: Option<IssueWalk<'a>>,
    ) -> IssuePageRequest<'a> {
        IssuePageRequest {
            workspace_id: WORKSPACE,
            team_id: None,
            filters,
            clauses: &[],
            sort,
            resume,
            limit: 3,
        }
    }

    let first = list_issues_page(db, &request(&filters, sort, None)).await.expect("page 1");
    assert_eq!(first.total, 8);
    let mut seen: Vec<String> = first.issues.iter().map(|r| r.issue_id.clone()).collect();
    let last = IssueSortKey::from(first.issues.last().expect("a full first page"));
    // The unreturned issue with the highest sort position.
    let victim = expected_order(&fixtures, IssueSortField::Number, SortDir::Asc, |_| true)[7];

    // A real edit: stamped by the database clock, after the snapshot. SQLite
    // stamps whole seconds, so wait one out.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let later = if db.is_postgres() { "NOW()" } else { "datetime('now')" };
    db_execute!(
        db,
        &format!("UPDATE issues SET title = 'edited', updated_at = {later} WHERE issue_id = $1"),
        victim
    )
    .expect("modify an unreturned issue mid-walk");

    let mut after = last;
    let mut served = first.served_count;
    loop {
        let page = list_issues_page(
            db,
            &request(
                &filters,
                sort,
                Some(IssueWalk {
                    after: &after,
                    snapshot_at: &first.snapshot_at,
                    total: first.total,
                    served,
                }),
            ),
        )
        .await
        .expect("a later page");
        assert_eq!(page.total, 8, "total is constant for the walk");
        assert_eq!(page.snapshot_at, first.snapshot_at);
        served = page.served_count;
        seen.extend(page.issues.iter().map(|r| r.issue_id.clone()));
        match (page.has_more, page.issues.last()) {
            (true, Some(l)) => after = IssueSortKey::from(l),
            _ => break,
        }
    }
    assert_eq!(served, 7, "unmodified-walk rows served");
    let mut expected: Vec<&str> =
        expected_order(&fixtures, IssueSortField::Number, SortDir::Asc, |_| true);
    expected.retain(|id| *id != victim);
    assert_eq!(seen, expected, "every unmodified issue once; the edited one is not in this walk");

    // A fresh walk takes a new snapshot, which includes the edit.
    let fresh = walk_list(db, sort, &[], 100, 8).await;
    assert!(fresh.iter().any(|id| id == victim));
}
}

// ─── Search ──────────────────────────────────────────────────────────────────

fn hit_numbers(response: &trakkt_auth::search_service::SearchResponse) -> Vec<(String, i64)> {
    let mut hits: Vec<(String, i64)> = response
        .results
        .iter()
        .map(|r| (r.team_key.clone(), r.number))
        .collect();
    hits.sort();
    hits.dedup();
    hits
}

dual_backend_test! {
    /// TRA-10114: search applies only the filters the caller set, and every
    /// filter's bind position lines up on this backend.
    ///
    /// The Postgres arm numbers its placeholders as query `$1`, workspace `$2`,
    /// team `$3`, then the status binds, then the identifier binds, across every
    /// UNION arm. A shifted placeholder fails to execute or filters on the wrong
    /// value, so the cases combine neighbouring binds: team + status_id, team +
    /// status_id + categories, and an identifier (number and key binds) with
    /// team + one category, and with team + status_id + two categories, which
    /// makes the status binds longer than one entry.
    async fn search_applies_only_explicit_filters_with_aligned_binds(db) {
        use trakkt_auth::search_service::{search, SearchParams};

        seed_tenancy(db).await;
        seed_team(db, "team_other", WORKSPACE, "OTH")
            .await
            .expect("seed a second team the team filter must exclude");

        // DIA-1 Backlog, DIA-2 Done, DIA-3 Cancelled, DIA-4 Done + archived.
        for n in 1..=4 {
            create_issue(db, &format!("Zebra issue {n}")).await;
        }
        // OTH-1 Done, in the other team.
        trakkt_auth::issue_service::create_issue(
            db,
            &CreateIssueParams {
                workspace_id: WORKSPACE.to_owned(),
                team_id: "team_other".to_owned(),
                creator_id: USER.to_owned(),
                title: "Zebra other team".to_owned(),
                description: None,
                priority: 0,
                assignee_id: None,
                due_date: None,
                label_ids: Vec::new(),
                project_id: None,
                milestone_id: None,
                estimate: None,
            },
            None,
        )
        .await
        .expect("create the other team's issue");

        for (team, number, status) in [
            (TEAM, 2, "done"),
            (TEAM, 3, "cancelled"),
            (TEAM, 4, "done"),
            ("team_other", 1, "done"),
        ] {
            let status_id = format!("{WORKSPACE}::{status}");
            db_execute!(
                db,
                "UPDATE issues SET status_id = $1 WHERE team_id = $2 AND number = $3",
                &status_id, team, number
            )
            .expect("move the fixture issue to a closed status");
        }
        db_execute!(
            db,
            "UPDATE issues SET archived_at = CURRENT_TIMESTAMP WHERE team_id = $1 AND number = 4",
            TEAM
        )
        .expect("archive the fixture issue");

        let base = |query: &str| SearchParams {
            query: query.to_owned(),
            workspace_id: WORKSPACE.to_owned(),
            team_id: None,
            exclude_archived: false,
            exclude_closed: false,
            status_id: None,
            status_categories: None,
            clauses: Vec::new(),
            include_comments: false,
            limit: 50,
            offset: 0,
        };
        let dia = |n: i64| ("DIA".to_owned(), n);
        let oth = |n: i64| ("OTH".to_owned(), n);

        // No filters: every status, archived included, both teams.
        let all = search(db, &base("Zebra")).await.expect("unfiltered search");
        assert_eq!(hit_numbers(&all), vec![dia(1), dia(2), dia(3), dia(4), oth(1)]);

        // Status category filter alone.
        let mut p = base("Zebra");
        p.status_categories = Some(vec!["completed".to_owned(), "cancelled".to_owned()]);
        let closed = search(db, &p).await.expect("category search");
        assert_eq!(hit_numbers(&closed), vec![dia(2), dia(3), dia(4), oth(1)]);

        // Status id filter + team filter: binds $3 (team) and $4 (status).
        let mut p = base("Zebra");
        p.team_id = Some(TEAM.to_owned());
        p.status_id = Some(format!("{WORKSPACE}::done"));
        let done_in_team = search(db, &p).await.expect("status id + team search");
        assert_eq!(hit_numbers(&done_in_team), vec![dia(2), dia(4)]);

        // Team + status id + categories together.
        let mut p = base("Zebra");
        p.team_id = Some("team_other".to_owned());
        p.status_id = Some(format!("{WORKSPACE}::done"));
        p.status_categories = Some(vec!["completed".to_owned()]);
        let other = search(db, &p).await.expect("team + status + category search");
        assert_eq!(hit_numbers(&other), vec![oth(1)]);

        // Identifier on a Done issue, with and without other binds.
        let ident = search(db, &base("DIA-2")).await.expect("identifier search");
        assert_eq!(hit_numbers(&ident), vec![dia(2)]);
        let mut p = base("DIA-2");
        p.team_id = Some(TEAM.to_owned());
        p.status_categories = Some(vec!["completed".to_owned()]);
        let ident_filtered = search(db, &p).await.expect("identifier + team + category");
        assert_eq!(hit_numbers(&ident_filtered), vec![dia(2)]);
        // Identifier with team + status_id + two categories: the status binds are
        // three long, so the identifier number/key binds must start after them.
        let mut p = base("DIA-2");
        p.team_id = Some(TEAM.to_owned());
        p.status_id = Some(format!("{WORKSPACE}::done"));
        p.status_categories = Some(vec!["completed".to_owned(), "cancelled".to_owned()]);
        let ident_long = search(db, &p).await.expect("identifier + team + status_id + categories");
        assert_eq!(hit_numbers(&ident_long), vec![dia(2)]);
        // Same binds, but a status_id that does not match the issue.
        p.status_id = Some(format!("{WORKSPACE}::todo"));
        let ident_long_miss = search(db, &p).await.expect("identifier with non-matching status_id");
        assert!(hit_numbers(&ident_long_miss).is_empty());
        // The identifier honours a filter the caller set that excludes it.
        p.status_categories = Some(vec!["started".to_owned()]);
        let ident_excluded = search(db, &p).await.expect("identifier excluded by filter");
        assert!(hit_numbers(&ident_excluded).is_empty());

        // Filters that add conditions but no bind values (both exclusion flags,
        // a boolean clause, an empty Starred set) must still execute.
        let mut p = base("Zebra");
        p.exclude_closed = true;
        p.exclude_archived = true;
        let no_binds = search(db, &p).await.expect("no-bind conditions");
        assert_eq!(hit_numbers(&no_binds), vec![dia(1)]);
        let mut p = base("Zebra");
        p.clauses = vec![clause("is_blocked", "none_of", &[])];
        let boolean_only = search(db, &p).await.expect("boolean clause with no binds");
        assert_eq!(hit_numbers(&boolean_only), vec![dia(1), dia(2), dia(3), dia(4), oth(1)]);
        let mut p = base("Zebra");
        p.clauses = vec![clause("issue_id", "any_of", &[])];
        let no_stars = search(db, &p).await.expect("empty starred set");
        assert!(hit_numbers(&no_stars).is_empty());

        // Explicit archived exclusion.
        let mut p = base("Zebra");
        p.exclude_archived = true;
        let live = search(db, &p).await.expect("archived-excluded search");
        assert_eq!(hit_numbers(&live), vec![dia(1), dia(2), dia(3), oth(1)]);

        // Explicit closed exclusion (legacy include_closed=false).
        let mut p = base("Zebra");
        p.exclude_closed = true;
        let open = search(db, &p).await.expect("closed-excluded search");
        assert_eq!(hit_numbers(&open), vec![dia(1)]);
    }
}

// ─── Search: composable filter clauses ───────────────────────────────────────

/// Seed one workspace with eight "Parity" issues that exercise every field of
/// the composable filter model, and return their IDs by number.
///
/// 1: Todo, urgent, label A, project P        2: Done, high, labels A+B, parent of 3
/// 3: Todo, medium, sub-issue of 2            4: In Progress, low, blocks 5
/// 5: Todo, no priority, blocked by 4         6: Done, urgent, blocks 7
/// 7: Todo, medium, "blocked" by a closed issue   8: Todo, low, archived
async fn seed_parity_fixture(db: &DbPool) -> (HashMap<i64, String>, Vec<String>, String) {
    use trakkt_auth::{issue_service, label_service, project_service, relation_service};

    seed_tenancy(db).await;
    let mut ids: HashMap<i64, String> = HashMap::new();
    for n in 1..=8 {
        let issue = create_issue(db, &format!("Parity issue {n}")).await;
        ids.insert(issue.number as i64, issue.issue_id);
    }
    let label_a = label_service::create_label(db, WORKSPACE, "A", "#111111", Some(TEAM), None)
        .await
        .expect("label A");
    let label_b = label_service::create_label(db, WORKSPACE, "B", "#222222", Some(TEAM), None)
        .await
        .expect("label B");
    let project = project_service::create_project(
        db,
        &project_service::CreateProjectParams {
            workspace_id: WORKSPACE,
            name: "Parity project",
            description: None,
            icon: None,
            color: None,
            lead_id: None,
            start_date: None,
            target_date: None,
        },
        None,
    )
    .await
    .expect("project");

    for (n, labels) in [(1, vec![&label_a]), (2, vec![&label_a, &label_b])] {
        let label_ids: Vec<String> = labels.iter().map(|l| l.label_id.clone()).collect();
        issue_service::set_issue_labels(
            db,
            &ids[&n],
            &label_ids,
            Some(USER),
            ActionSource::Api,
            None,
            None,
        )
        .await
        .expect("set labels");
    }
    db_execute!(db, "UPDATE issues SET project_id = $1 WHERE issue_id = $2", &project.project_id, &ids[&1])
        .expect("set project");

    for (n, priority, status) in [
        (1, 1, "todo"),
        (2, 2, "done"),
        (3, 3, "todo"),
        (4, 4, "in_progress"),
        (5, 0, "todo"),
        (6, 1, "done"),
        (7, 3, "todo"),
        (8, 4, "todo"),
    ] {
        let status_id = format!("{WORKSPACE}::{status}");
        db_execute!(
            db,
            "UPDATE issues SET priority = $1, status_id = $2 WHERE issue_id = $3",
            priority, &status_id, &ids[&n]
        )
        .expect("set priority and status");
    }
    db_execute!(db, "UPDATE issues SET archived_at = CURRENT_TIMESTAMP WHERE issue_id = $1", &ids[&8])
        .expect("archive issue 8");

    relation_service::set_parent(db, WORKSPACE, &ids[&3], &ids[&2], Some(USER), ActionSource::Api, None, None)
        .await
        .expect("parent 2 -> 3");
    for (blocker, blocked) in [(4, 5), (6, 7)] {
        relation_service::create_relation(
            db, WORKSPACE, &ids[&blocker], &ids[&blocked], "blocks",
            Some(USER), ActionSource::Api, None, None,
        )
        .await
        .expect("blocks relation");
    }
    (ids, vec![label_a.label_id, label_b.label_id], project.project_id)
}

fn clause(field: &str, operator: &str, values: &[&str]) -> trakkt_types::api::FilterClause {
    trakkt_types::api::FilterClause {
        field: field.to_owned(),
        operator: operator.to_owned(),
        values: values.iter().map(|v| (*v).to_owned()).collect(),
    }
}

dual_backend_test! {
    /// TRA-10114: every composable filter clause the issue list understands is
    /// applied by the search itself, with the same meaning as
    /// `FilterClause::matches`, on both backends.
    ///
    /// For each field/operator pair the SQL search must return exactly the
    /// issues `matches` accepts out of the full issue list (archived included,
    /// since search has no hidden defaults). Clause values sit at different
    /// placeholder positions in the combined cases, so a bind-order mistake on
    /// Postgres changes or fails a result.
    async fn search_filter_clauses_match_the_issue_list_semantics(db) {
        use trakkt_auth::search_service::{search, SearchParams};
        use trakkt_types::models::IssueFilters;

        let (ids, labels, project) = seed_parity_fixture(db).await;
        let (label_a, label_b) = (labels[0].as_str(), labels[1].as_str());
        let done = format!("{WORKSPACE}::done");
        let todo = format!("{WORKSPACE}::todo");

        let all = trakkt_auth::issue_service::list_issues(
            db,
            WORKSPACE,
            None,
            &IssueFilters { include_archived: Some(true), ..IssueFilters::default() },
        )
        .await
        .expect("list every issue");
        assert_eq!(all.len(), 8);

        let case_sets: Vec<Vec<trakkt_types::api::FilterClause>> = vec![
            vec![clause("status", "any_of", &[&done])],
            vec![clause("status", "none_of", &[&done, &todo])],
            vec![clause("priority", "any_of", &["1", "3"])],
            vec![clause("priority", "none_of", &["1", "x"])],
            vec![clause("priority", "any_of", &["x"])],
            vec![clause("priority", "any_of", &["0"])],
            vec![clause("label", "any_of", &[label_a, label_b])],
            vec![clause("label", "all_of", &[label_a, label_b])],
            vec![clause("label", "all_of", &[label_a, label_a])],
            vec![clause("label", "not_any_of", &[label_b])],
            vec![clause("label", "none_of", &[label_b])],
            vec![clause("label", "not_all_of", &[label_a, label_b])],
            vec![clause("project", "any_of", &[&project])],
            vec![clause("project", "none_of", &[&project])],
            vec![clause("is_sub_issue", "any_of", &[])],
            vec![clause("is_sub_issue", "none_of", &[])],
            vec![clause("is_parent", "any_of", &[])],
            vec![clause("is_parent", "none_of", &[])],
            vec![clause("is_blocked", "any_of", &[])],
            vec![clause("is_blocked", "none_of", &[])],
            vec![clause("is_blocking", "any_of", &[])],
            vec![clause("is_blocking", "none_of", &[])],
            vec![clause("has_relations", "any_of", &[])],
            vec![clause("has_relations", "none_of", &[])],
            vec![clause("issue_id", "any_of", &[&ids[&1], &ids[&3]])],
            vec![clause("issue_id", "none_of", &[&ids[&1]])],
            // An empty Starred set restricts to nothing; excluding nothing
            // restricts to everything.
            vec![clause("issue_id", "any_of", &[])],
            vec![clause("issue_id", "none_of", &[])],
            // Pass-through clauses constrain nothing.
            vec![clause("status", "any_of", &[])],
            vec![clause("nope", "any_of", &["x"])],
            // Combined: status + priority + label + relations in one query.
            vec![
                clause("status", "none_of", &[&done]),
                clause("priority", "any_of", &["0", "1", "3"]),
                clause("label", "not_any_of", &[label_b]),
                clause("is_blocked", "none_of", &[]),
            ],
            vec![
                clause("label", "any_of", &[label_a]),
                clause("project", "none_of", &[&project]),
            ],
        ];

        // Identifier queries with clauses: the clause binds sit before the
        // identifier number/key binds, and a clause the user set still filters
        // the identifier match.
        let identifier_cases = vec![
            (vec![clause("priority", "any_of", &["2"])], true),
            (vec![clause("priority", "any_of", &["1"])], false),
            (vec![clause("status", "any_of", &[&done])], true),
            (vec![clause("status", "none_of", &[&done])], false),
            (vec![clause("is_blocked", "any_of", &[])], false),
            (vec![clause("label", "any_of", &[label_a])], true),
            (vec![clause("label", "not_any_of", &[label_a])], false),
        ];
        for (clauses, expect_match) in identifier_cases {
            let response = search(
                db,
                &SearchParams {
                    query: "DIA-2".to_owned(),
                    workspace_id: WORKSPACE.to_owned(),
                    team_id: Some(TEAM.to_owned()),
                    exclude_archived: false,
                    exclude_closed: false,
                    status_id: None,
                    status_categories: None,
                    clauses: clauses.clone(),
                    include_comments: false,
                    limit: 50,
                    offset: 0,
                },
            )
            .await
            .unwrap_or_else(|e| panic!("identifier search with {clauses:?}: {e}"));
            let numbers: Vec<i64> = response.results.iter().map(|r| r.number).collect();
            let expected = if expect_match { vec![2] } else { Vec::new() };
            assert_eq!(numbers, expected, "identifier search with {clauses:?}");
        }

        for clauses in case_sets {
            let mut expected: Vec<i64> = all
                .iter()
                .filter(|issue| clauses.iter().all(|c| c.matches(issue)))
                .map(|issue| issue.number as i64)
                .collect();
            expected.sort_unstable();

            // Alone, and again behind a team filter and a status filter so the
            // clause placeholders start further along.
            for (team, status_categories) in [
                (None, None),
                (Some(TEAM.to_owned()), Some(vec!["unstarted".to_owned(), "completed".to_owned(), "started".to_owned(), "backlog".to_owned(), "cancelled".to_owned()])),
            ] {
                let response = search(
                    db,
                    &SearchParams {
                        query: "Parity".to_owned(),
                        workspace_id: WORKSPACE.to_owned(),
                        team_id: team,
                        exclude_archived: false,
                        exclude_closed: false,
                        status_id: None,
                        status_categories,
                        clauses: clauses.clone(),
                        include_comments: false,
                        limit: 50,
                        offset: 0,
                    },
                )
                .await
                .unwrap_or_else(|e| panic!("search with {clauses:?}: {e}"));
                let mut actual: Vec<i64> = response.results.iter().map(|r| r.number).collect();
                actual.sort_unstable();
                assert_eq!(actual, expected, "search disagrees with FilterClause::matches for {clauses:?}");
            }
        }
    }
}

dual_backend_test! {
    /// TRA-10114: a filter narrows what is searched, not just what is shown, so
    /// matches beyond the first page are filtered correctly; and the fetch cap
    /// counts distinct issues, so one issue's many matching comments cannot
    /// crowd other issues out of the result.
    async fn search_filters_apply_before_paging_and_the_cap_counts_distinct_issues(db) {
        use trakkt_auth::search_service::{search, SearchParams, SEARCH_FETCH_CAP};

        seed_tenancy(db).await;
        let mut issue_ids = Vec::new();
        for n in 1..=4 {
            issue_ids.push(create_issue(db, &format!("Crowd issue {n}")).await.issue_id);
        }
        issue_ids.sort();
        // The issue whose ID sorts first gets more matching comments than the cap.
        let crowder = issue_ids[0].clone();
        for k in 0..(SEARCH_FETCH_CAP + 100) {
            db_execute!(
                db,
                "INSERT INTO comments (comment_id, issue_id, user_id, body) VALUES ($1, $2, $3, $4)",
                &format!("c-{k}"), &crowder, USER, "Crowd comment"
            )
            .expect("insert a matching comment");
        }
        // Only the last issue is urgent: it must be found with page size one.
        let last = issue_ids[3].clone();
        db_execute!(db, "UPDATE issues SET priority = 1 WHERE issue_id = $1", &last)
            .expect("set priority");

        let base = |clauses: Vec<trakkt_types::api::FilterClause>, limit: i64| SearchParams {
            query: "Crowd".to_owned(),
            workspace_id: WORKSPACE.to_owned(),
            team_id: None,
            exclude_archived: false,
            exclude_closed: false,
            status_id: None,
            status_categories: None,
            clauses,
            include_comments: true,
            limit,
            offset: 0,
        };

        let everything = search(db, &base(Vec::new(), 50)).await.expect("unfiltered search");
        let mut found: Vec<String> = everything.results.iter().map(|r| r.issue_id.clone()).collect();
        found.sort();
        assert_eq!(found, issue_ids, "comment rows crowded other issues out of the result");
        assert_eq!(everything.total, 4);
        assert!(!everything.truncated, "four distinct issues are far below the cap");

        let urgent = search(db, &base(vec![clause("priority", "any_of", &["1"])], 1))
            .await
            .expect("filtered, page size one");
        assert_eq!(urgent.total, 1);
        assert_eq!(urgent.results.len(), 1);
        assert_eq!(urgent.results[0].issue_id, last);
    }
}
