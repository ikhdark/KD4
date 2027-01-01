//! Owns the stored index of past turns: which rollouts it covers, its rows and the ranked search.
//! Extraction from a rollout is in `codex_rollout::turn_history`.

mod words;

use std::collections::BTreeMap;
use std::path::PathBuf;

use codex_protocol::ThreadId;
use serde::Deserialize;
use serde::Serialize;
use sqlx::QueryBuilder;
use sqlx::Row;
use sqlx::Sqlite;
use sqlx::sqlite::SqliteRow;

use super::StateRuntime;

/// Raise it when extraction changes, so that every rollout is read again.
const FORMAT: i64 = 1;
/// Word matches that are ranked with the facts SQLite does not weigh.
pub const MAX_CANDIDATES: i64 = 400;
/// The age at which a turn counts half as much as one that just ended.
const HALF_LIFE_DAYS: f64 = 7.0;
/// An old turn that fits the query still beats a recent one that barely does.
const MIN_AGE_WEIGHT: f64 = 0.2;
const MILLIS_PER_DAY: f64 = 86_400_000.0;
/// What a turn adds to its score for each queried file that it changed.
const FILE_WEIGHT: f64 = 12.0;
/// Results that one root turn gets, its own and those of its workers.
const MAX_PER_TEAM: usize = 2;

/// The threads whose history one question may use.
#[derive(Clone, Debug)]
pub struct TurnHistoryScope {
    /// Checkout root of the project, or the folder itself outside a repository.
    pub root: PathBuf,
    /// Worktrees below a checkout belong to its project. Folders below another folder can be anything.
    pub includes_below: bool,
    /// Finds checkouts of the same repository elsewhere.
    pub origin: Option<String>,
}

/// Where the next pass over a rollout resumes, and what it must find there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnHistoryFrontier {
    pub offset: u64,
    pub line: u64,
    pub sha256: String,
    pub seen_bytes: u64,
}

/// One rollout that the index may have to read.
#[derive(Clone, Debug)]
pub struct TurnHistorySource {
    pub thread_id: ThreadId,
    pub rollout_path: PathBuf,
    pub updated_at_ms: i64,
    /// Absent if it was never read, or read by another version of the extraction.
    pub frontier: Option<TurnHistoryFrontier>,
    /// Whether the thread changed after it was read.
    pub changed: bool,
}

/// A file that a turn changed through the patch tool.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct TurnEdit {
    pub path: String,
    /// Content that the turn left. Absent after a deletion, or if it was not recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
}

/// A command that did more than read.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct TurnCommand {
    pub command: String,
    pub line: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// End of the output of a failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

/// The facts of one turn. Line numbers are those of the uncompressed rollout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnHistoryEntry {
    pub turn_id: String,
    pub first_line: u64,
    pub last_line: u64,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    /// Whether a user or an agent asked for it.
    pub instructed: bool,
    /// Empty if the rollout has no readable text of it.
    pub request: String,
    pub outcome: Option<String>,
    pub edits: Vec<TurnEdit>,
    pub commands: Vec<TurnCommand>,
}

/// What one pass found.
#[derive(Clone, Debug)]
pub struct TurnHistoryPass {
    /// The frontier this pass resumed from.
    pub resumed_from: Option<TurnHistoryFrontier>,
    pub frontier: TurnHistoryFrontier,
    pub turns: Vec<TurnHistoryEntry>,
    /// Instructed turns from before the pass that a rollback in it removed, with all turns after them.
    pub removed_before: u32,
}

/// A stored turn with the thread it belongs to.
#[derive(Clone, Debug)]
pub struct TurnHistoryHit {
    pub thread_id: ThreadId,
    pub rollout_path: PathBuf,
    /// Folder the thread worked in.
    pub cwd: PathBuf,
    /// Set for a worker thread.
    pub parent_thread_id: Option<String>,
    pub parent_turn_id: Option<String>,
    pub agent_path: Option<String>,
    pub turn: TurnHistoryEntry,
}

/// What to look for. Without words and files, the newest turns come first.
#[derive(Clone, Debug, Default)]
pub struct TurnHistoryQuery {
    pub text: String,
    /// Path ends, such as `src/session/turn.rs`.
    pub files: Vec<String>,
    pub thread_id: Option<ThreadId>,
    pub since_ms: Option<i64>,
    pub include_workers: bool,
    /// The turn that asks. It is not history yet.
    pub exclude_turn: Option<String>,
    pub limit: usize,
}

/// The result of a search.
#[derive(Clone, Debug, Default)]
pub struct TurnHistoryFound {
    /// The best turns, each with the number of matching turns of the same team that are not shown.
    pub hits: Vec<(TurnHistoryHit, usize)>,
    /// At most MAX_CANDIDATES for the words and as many for the files.
    pub matched: usize,
    /// The words that were looked for.
    pub terms: Vec<String>,
}

const HIT_COLUMNS: &str = "turn_history.id, turn_history.thread_id, turn_id, first_line, last_line,
    started_at_ms, ended_at_ms, instructed, turn_history.request, turn_history.outcome, edits, turn_history.commands,
    threads.rollout_path, threads.cwd, threads.agent_path,
    thread_spawn_edges.parent_thread_id, thread_spawn_edges.parent_turn_id";
impl TurnHistoryQuery {
    /// Whether the query asks for this file.
    pub fn names(&self, path: &str) -> bool {
        self.files.iter().map(|file| stored_path(file)).any(|file| !file.is_empty() && ends_with(path, &file))
    }
}

const CANDIDATE_COLUMNS: &str = "turn_history.id, turn_history.thread_id, turn_id, ended_at_ms, edits,
    thread_spawn_edges.parent_thread_id, thread_spawn_edges.parent_turn_id";
const THREAD_TABLES: &str = "JOIN threads ON threads.id = turn_history.thread_id
    LEFT JOIN thread_spawn_edges ON thread_spawn_edges.child_thread_id = turn_history.thread_id";

/// The facts that decide the rank of a turn.
struct Candidate {
    ended_at_ms: i64,
    words: f64,
    /// Queried files that the turn changed.
    files: usize,
    /// The root turn that the work belongs to.
    team: String,
}

impl Candidate {
    fn new(row: &SqliteRow, words: f64, files: &[String]) -> anyhow::Result<Self> {
        let files = if files.is_empty() {
            0
        } else {
            let edits = serde_json::from_str::<Vec<TurnEdit>>(row.get("edits"))?;
            files.iter().filter(|file| edits.iter().any(|edit| ends_with(&edit.path, file))).count()
        };
        let parent = (row.get::<Option<String>, _>("parent_thread_id"), row.get::<Option<String>, _>("parent_turn_id"));
        let team = match parent {
            (Some(thread), Some(turn)) => format!("{thread}/{turn}"),
            _ => format!("{}/{}", row.get::<String, _>("thread_id"), row.get::<String, _>("turn_id")),
        };
        Ok(Self { ended_at_ms: row.get("ended_at_ms"), words, files, team })
    }

    /// Zero without words and files, so that the newest turns come first.
    fn score(&self, now_ms: i64) -> f64 {
        let days = (now_ms - self.ended_at_ms).max(0) as f64 / MILLIS_PER_DAY;
        let age = 0.5_f64.powf(days / HALF_LIFE_DAYS).max(MIN_AGE_WEIGHT);
        (self.words + FILE_WEIGHT * self.files as f64) * age
    }
}

/// Stored paths can have the `\\?\` prefix and either separator. SQLite's `lower` only changes ASCII as well.
fn stored_path(path: &str) -> String {
    let path = path.replace('\\', "/").to_ascii_lowercase();
    path.strip_prefix("//?/").unwrap_or(&path).trim_end_matches('/').to_owned()
}

fn push_scope(query: &mut QueryBuilder<Sqlite>, scope: &TurnHistoryScope) {
    const CWD: &str = "lower(replace(threads.cwd, '\\', '/'))";
    let root = stored_path(&scope.root.to_string_lossy());
    query.push("(");
    for (index, root) in [format!("//?/{root}"), root].into_iter().enumerate() {
        if index > 0 {
            query.push(" OR ");
        }
        query.push(format!("{CWD} = ")).push_bind(root.clone());
        if !scope.includes_below {
            continue;
        }
        // `0` follows `/`, so this is the range of every path below the folder.
        query.push(format!(" OR ({CWD} >= ")).push_bind(format!("{root}/"));
        query.push(format!(" AND {CWD} < ")).push_bind(format!("{root}0")).push(")");
    }
    if let Some(origin) = &scope.origin {
        query.push(" OR threads.git_origin_url = ").push_bind(origin.clone());
    }
    query.push(")");
}

fn hit(row: &SqliteRow) -> anyhow::Result<TurnHistoryHit> {
    let unsigned = |name: &str| u64::try_from(row.get::<i64, _>(name)).unwrap_or_default();
    Ok(TurnHistoryHit {
        thread_id: ThreadId::try_from(row.get::<String, _>("thread_id"))?,
        rollout_path: row.get::<String, _>("rollout_path").into(),
        cwd: row.get::<String, _>("cwd").into(),
        parent_thread_id: row.get("parent_thread_id"),
        parent_turn_id: row.get("parent_turn_id"),
        agent_path: row.get("agent_path"),
        turn: TurnHistoryEntry {
            turn_id: row.get("turn_id"),
            first_line: unsigned("first_line"),
            last_line: unsigned("last_line"),
            started_at_ms: row.get("started_at_ms"),
            ended_at_ms: row.get("ended_at_ms"),
            instructed: row.get("instructed"),
            request: row.get("request"),
            outcome: row.get("outcome"),
            edits: serde_json::from_str(row.get("edits"))?,
            commands: serde_json::from_str(row.get("commands"))?,
        },
    })
}

impl StateRuntime {
    /// The project's rollouts, the most recently active first.
    pub async fn turn_history_sources(&self, scope: &TurnHistoryScope) -> anyhow::Result<Vec<TurnHistorySource>> {
        let mut query = QueryBuilder::new(
            "SELECT threads.id, threads.rollout_path, threads.updated_at_ms, format, resume_offset,
                resume_line, resume_sha256, seen_bytes, thread_updated_at_ms
             FROM threads INDEXED BY idx_threads_turn_history_scope LEFT JOIN turn_history_sources ON turn_history_sources.thread_id = threads.id
             WHERE threads.rollout_path <> '' AND ",
        );
        push_scope(&mut query, scope);
        query.push(" ORDER BY threads.updated_at_ms DESC");
        query.build().fetch_all(self.pool.as_ref()).await?.iter().map(|row| {
            let updated_at_ms = row.get::<Option<i64>, _>("updated_at_ms").unwrap_or_default();
            let frontier = (row.get::<Option<i64>, _>("format") == Some(FORMAT)).then(|| TurnHistoryFrontier {
                offset: row.get::<i64, _>("resume_offset").cast_unsigned(),
                line: row.get::<i64, _>("resume_line").cast_unsigned(),
                sha256: row.get("resume_sha256"),
                seen_bytes: row.get::<i64, _>("seen_bytes").cast_unsigned(),
            });
            Ok(TurnHistorySource {
                thread_id: ThreadId::try_from(row.get::<String, _>("id"))?,
                rollout_path: row.get::<String, _>("rollout_path").into(),
                updated_at_ms,
                changed: frontier.is_none()
                    || row.get::<Option<i64>, _>("thread_updated_at_ms") != Some(updated_at_ms),
                frontier,
            })
        }).collect()
    }

    /// Stores one pass. Another process can have stored a pass from the same place first; then this one
    /// changes nothing and returns false.
    pub async fn store_turn_history(&self, source: &TurnHistorySource, pass: &TurnHistoryPass) -> anyhow::Result<bool> {
        let thread = source.thread_id.to_string();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        // A thread that was deleted meanwhile must not leave its texts behind.
        let stored = sqlx::query(
            "SELECT format, resume_offset, resume_sha256, seen_bytes FROM threads
             LEFT JOIN turn_history_sources ON thread_id = threads.id WHERE threads.id = ?",
        ).bind(&thread).fetch_optional(&mut *tx).await?;
        let Some(stored) = stored else { return Ok(false) };
        let expected = source.frontier.as_ref()
            .map(|frontier| (frontier.offset.cast_signed(), frontier.sha256.clone(), frontier.seen_bytes.cast_signed()));
        let found = (stored.get::<Option<i64>, _>("format") == Some(FORMAT))
            .then(|| (stored.get::<i64, _>("resume_offset"), stored.get::<String, _>("resume_sha256"), stored.get::<i64, _>("seen_bytes")));
        if found != expected {
            return Ok(false);
        }
        let from_line = pass.resumed_from.as_ref().map_or(0, |frontier| frontier.line).cast_signed();
        sqlx::query("DELETE FROM turn_history WHERE thread_id = ? AND first_line >= ?")
            .bind(&thread).bind(from_line).execute(&mut *tx).await?;
        if pass.removed_before > 0 {
            sqlx::query(
                "DELETE FROM turn_history WHERE thread_id = ?1 AND first_line >= coalesce((
                    SELECT first_line FROM turn_history WHERE thread_id = ?1 AND instructed
                    ORDER BY first_line DESC LIMIT 1 OFFSET ?2), 0)",
            ).bind(&thread).bind(i64::from(pass.removed_before) - 1).execute(&mut *tx).await?;
        }
        for turn in &pass.turns {
            // A late record of an earlier turn starts no second one.
            let inserted = sqlx::query_scalar::<_, i64>(
                "INSERT INTO turn_history(thread_id, turn_id, first_line, last_line, started_at_ms, ended_at_ms,
                    instructed, request, outcome, edits, commands)
                 VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(thread_id, turn_id) DO NOTHING RETURNING id",
            )
            .bind(&thread).bind(&turn.turn_id)
            .bind(turn.first_line.cast_signed()).bind(turn.last_line.cast_signed())
            .bind(turn.started_at_ms).bind(turn.ended_at_ms).bind(turn.instructed)
            .bind(&turn.request).bind(&turn.outcome)
            .bind(serde_json::to_string(&turn.edits)?).bind(serde_json::to_string(&turn.commands)?)
            .fetch_optional(&mut *tx).await?;
            let Some(id) = inserted else { continue };
            let paths = turn.edits.iter().map(|edit| edit.path.as_str()).collect::<Vec<_>>().join("\n");
            let commands = turn.commands.iter().map(|run| run.command.as_str()).collect::<Vec<_>>().join("\n");
            sqlx::query("INSERT INTO turn_history_words(rowid, request, outcome, paths, commands) VALUES(?, ?, ?, ?, ?)")
                .bind(id).bind(words::indexed(&turn.request))
                .bind(words::indexed(turn.outcome.as_deref().unwrap_or_default()))
                .bind(words::indexed(&paths)).bind(words::indexed(&commands))
                .execute(&mut *tx).await?;
        }
        sqlx::query(
            "INSERT OR REPLACE INTO turn_history_sources(thread_id, format, resume_offset, resume_line,
                resume_sha256, seen_bytes, thread_updated_at_ms) VALUES(?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&thread).bind(FORMAT)
        .bind(pass.frontier.offset.cast_signed()).bind(pass.frontier.line.cast_signed())
        .bind(&pass.frontier.sha256).bind(pass.frontier.seen_bytes.cast_signed())
        .bind(source.updated_at_ms).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Remembers that these threads have no rollout, so that the next question does not look for them.
    /// A thread that changes is looked at again. Turns that were read before stay.
    pub async fn store_missing_rollouts(&self, sources: &[TurnHistorySource]) -> anyhow::Result<()> {
        if sources.is_empty() {
            return Ok(());
        }
        let rows = sources.iter().map(|source| (source.thread_id.to_string(), source.updated_at_ms)).collect::<Vec<_>>();
        sqlx::query(
            "INSERT INTO turn_history_sources(thread_id, format, resume_offset, resume_line, resume_sha256,
                seen_bytes, thread_updated_at_ms)
             SELECT threads.id, ?, 0, 0, '', 0, gone.value ->> 1
             FROM json_each(?) AS gone JOIN threads ON threads.id = gone.value ->> 0 WHERE true
             ON CONFLICT(thread_id) DO UPDATE SET thread_updated_at_ms = excluded.thread_updated_at_ms",
        )
        .bind(FORMAT).bind(serde_json::to_string(&rows)?).execute(self.pool.as_ref()).await?;
        Ok(())
    }

    /// The turns that fit best, in order, and how many fit at all.
    pub async fn search_turn_history(
        &self, scope: &TurnHistoryScope, query: &TurnHistoryQuery, now_ms: i64,
    ) -> anyhow::Result<TurnHistoryFound> {
        let terms = words::queried(&query.text);
        let files = query.files.iter().map(|file| stored_path(file)).filter(|file| !file.is_empty()).collect::<Vec<_>>();
        if terms.is_empty() && files.is_empty() && !query.text.trim().is_empty() {
            // The newest turns are no answer to a question without a word to look for.
            return Ok(TurnHistoryFound::default());
        }
        let mut found = BTreeMap::new();
        if !terms.is_empty() {
            let mut sql = QueryBuilder::new(format!("SELECT {CANDIDATE_COLUMNS}, bm25(turn_history_words, 4.0, 2.0, 3.0, 1.0) AS distance
                FROM turn_history_words JOIN turn_history ON turn_history.id = turn_history_words.rowid {THREAD_TABLES}
                WHERE turn_history_words MATCH "));
            sql.push_bind(words::expression(&terms)).push(" AND ");
            push_scope(&mut sql, scope);
            push_filters(&mut sql, query);
            sql.push(" ORDER BY distance LIMIT ").push_bind(MAX_CANDIDATES);
            for row in sql.build().fetch_all(self.pool.as_ref()).await? {
                // SQLite gives better matches a lower number, below zero.
                let words = -row.get::<f64, _>("distance");
                found.insert(row.get::<i64, _>("id"), Candidate::new(&row, words, &files)?);
            }
        }
        if terms.is_empty() || !files.is_empty() {
            let mut sql = QueryBuilder::new(format!("SELECT {CANDIDATE_COLUMNS} FROM turn_history {THREAD_TABLES} WHERE "));
            push_scope(&mut sql, scope);
            push_filters(&mut sql, query);
            for (index, file) in files.iter().enumerate() {
                let name = file.rsplit('/').next().unwrap_or(file);
                sql.push(if index == 0 { " AND (" } else { " OR " });
                sql.push("instr(lower(edits), ").push_bind(name.to_owned()).push(") > 0");
            }
            sql.push(if files.is_empty() { "" } else { ")" });
            sql.push(" ORDER BY ended_at_ms DESC LIMIT ").push_bind(MAX_CANDIDATES);
            for row in sql.build().fetch_all(self.pool.as_ref()).await? {
                let id = row.get::<i64, _>("id");
                if !found.contains_key(&id) {
                    let candidate = Candidate::new(&row, 0.0, &files)?;
                    if files.is_empty() || candidate.files > 0 {
                        found.insert(id, candidate);
                    }
                }
            }
        }
        let matched = found.len();
        let mut ranked = found.into_iter().collect::<Vec<_>>();
        ranked.sort_by(|(_, left), (_, right)| {
            right.score(now_ms).total_cmp(&left.score(now_ms)).then(right.ended_at_ms.cmp(&left.ended_at_ms))
        });
        // A root turn and its workers report the same work. Show its best turns and count the others.
        let mut teams = BTreeMap::<String, usize>::new();
        let mut shown = Vec::new();
        for (id, candidate) in ranked {
            let seen = teams.entry(candidate.team.clone()).or_default();
            *seen += 1;
            if *seen <= MAX_PER_TEAM && shown.len() < query.limit {
                shown.push((id, candidate.team));
            }
        }
        let ids = serde_json::to_string(&shown.iter().map(|(id, _)| id).collect::<Vec<_>>())?;
        let sql = format!("SELECT {HIT_COLUMNS} FROM turn_history {THREAD_TABLES} WHERE turn_history.id IN (SELECT value FROM json_each(?))");
        let mut hits = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(ids).fetch_all(self.pool.as_ref()).await?.iter()
            .map(|row| Ok((row.get::<i64, _>("id"), hit(row)?)))
            .collect::<anyhow::Result<BTreeMap<_, _>>>()?;
        let hits = shown.iter().filter_map(|(id, team)| {
            let others = teams[team] - shown.iter().filter(|(_, other)| other == team).count();
            hits.remove(id).map(|hit| (hit, others))
        }).collect();
        Ok(TurnHistoryFound { hits, matched, terms })
    }
    /// A deleted row leaves its words in the index until this writes the index again.
    pub(super) async fn purge_deleted_turn_words(&self) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO turn_history_words(turn_history_words) VALUES('optimize')")
            .execute(self.pool.as_ref()).await?;
        Ok(())
    }

    pub async fn turn_history_entry(&self, scope: &TurnHistoryScope, thread: ThreadId, turn: &str) -> anyhow::Result<Option<TurnHistoryHit>> {
        let mut sql = QueryBuilder::new(format!("SELECT {HIT_COLUMNS} FROM turn_history {THREAD_TABLES} WHERE turn_history.thread_id = "));
        sql.push_bind(thread.to_string()).push(" AND turn_id = ").push_bind(turn.to_owned()).push(" AND ");
        push_scope(&mut sql, scope);
        sql.build().fetch_optional(self.pool.as_ref()).await?.as_ref().map(hit).transpose()
    }

    /// The turns of the workers that one turn started.
    pub async fn worker_turns(&self, thread: ThreadId, turn: &str) -> anyhow::Result<Vec<TurnHistoryHit>> {
        let sql = format!("SELECT {HIT_COLUMNS} FROM turn_history {THREAD_TABLES}
            WHERE parent_thread_id = ? AND parent_turn_id = ? ORDER BY started_at_ms");
        sqlx::query(sqlx::AssertSqlSafe(sql)).bind(thread.to_string()).bind(turn)
            .fetch_all(self.pool.as_ref()).await?.iter().map(hit).collect()
    }
}

fn push_filters(sql: &mut QueryBuilder<Sqlite>, query: &TurnHistoryQuery) {
    if let Some(thread) = query.thread_id {
        sql.push(" AND turn_history.thread_id = ").push_bind(thread.to_string());
    }
    if let Some(since) = query.since_ms {
        sql.push(" AND ended_at_ms >= ").push_bind(since);
    }
    if !query.include_workers {
        sql.push(" AND thread_spawn_edges.parent_thread_id IS NULL");
    }
    if let Some(turn) = &query.exclude_turn {
        sql.push(" AND turn_id <> ").push_bind(turn.clone());
    }
}

/// Whether a path ends in the given one, in whole components.
fn ends_with(path: &str, end: &str) -> bool {
    stored_path(path).strip_suffix(end).is_some_and(|folder| folder.is_empty() || folder.ends_with('/'))
}
