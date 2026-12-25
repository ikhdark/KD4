//! Persists projects and assignments, and lists projects with computed member recency.
//! Listing pagination precedes root hydration; cursor anchors preserve milliseconds and nulls.

use std::collections::BTreeMap;
use std::collections::HashSet;

use sqlx::QueryBuilder;
use sqlx::Row;
use sqlx::Sqlite;
use uuid::Uuid;

use super::StateRuntime;
use crate::CreatedProject;
use crate::Project;
use crate::ProjectRoot;
use crate::ProjectSortKey;
use crate::ProjectsPage;
use crate::SortDirection;

/// Starts the error for a thread that has no index row; callers match on it.
pub const THREAD_NOT_FOUND: &str = "thread not found";
/// Starts the error for a project that does not exist; callers match on it.
pub const PROJECT_NOT_FOUND: &str = "project not found";
const BEFORE_PROJECT_NOT_FOUND: &str = "before project not found";
const CANNOT_BE_MOVED: &str = "cannot be moved";
const DELETED_PROJECT_KEY: &str = "idempotency key refers to deleted project";
const INVALID_PROJECT_CURSOR: &str = "invalid project cursor";

/// Whether `create_project` refused a key whose project was deleted.
pub fn is_deleted_project_key_error(message: &str) -> bool {
    message.starts_with(DELETED_PROJECT_KEY)
}

/// Whether `list_projects` refused the cursor that the caller passed.
pub fn is_project_cursor_error(message: &str) -> bool {
    message.starts_with(INVALID_PROJECT_CURSOR)
}

/// Whether `move_project` refused the requested position.
pub fn is_project_move_error(message: &str) -> bool {
    message.starts_with(BEFORE_PROJECT_NOT_FOUND)
        || message.starts_with("project ") && message.contains(CANNOT_BE_MOVED)
}

// Keep even the widest batch (three binds per row) below SQLite's legacy 999-bind limit.
const PROJECT_WRITE_BATCH_SIZE: usize = 256;

const PROJECT_SELECT: &str = "SELECT projects.*,
    (SELECT MAX(recency_at_ms) FROM threads
     WHERE project_id = projects.id AND archived = 0) AS recency_at_ms
    FROM projects";

pub fn thread_not_found(thread_id: &impl std::fmt::Display) -> String {
    format!("{THREAD_NOT_FOUND}: {thread_id}")
}

pub fn project_not_found(project_id: &impl std::fmt::Display) -> String {
    format!("{PROJECT_NOT_FOUND}: {project_id}")
}

impl StateRuntime {
    pub async fn list_projects(
        &self,
        cursor: Option<&str>,
        limit: usize,
        sort_key: ProjectSortKey,
        sort_direction: SortDirection,
    ) -> anyhow::Result<ProjectsPage> {
        let mut query = project_list_query(cursor, limit, sort_key, sort_direction)?;
        let mut tx = self.pool.begin().await?;
        let rows = query.build().fetch_all(&mut *tx).await?;
        let has_more = rows.len() > limit;
        let mut projects = rows.iter().take(limit)
            .map(|row| project_from_row(row, Vec::new()))
            .collect::<anyhow::Result<Vec<_>>>()?;
        if !projects.is_empty() {
            let ids = serde_json::to_string(&projects.iter().map(|project| &project.id).collect::<Vec<_>>())?;
            let roots = sqlx::query_as::<_, (String, String)>(
                "SELECT project_id, path FROM project_roots \
                 WHERE project_id IN (SELECT value FROM json_each(?)) \
                 ORDER BY project_id, position",
            )
            .bind(ids)
            .fetch_all(&mut *tx)
            .await?;
            let mut by_project = BTreeMap::<String, Vec<ProjectRoot>>::new();
            for (id, path) in roots {
                by_project.entry(id).or_default().push(ProjectRoot { path });
            }
            for project in &mut projects {
                project.roots = by_project.remove(&project.id).unwrap_or_default();
            }
        }
        tx.commit().await?;
        let next_cursor =
            has_more.then(|| project_cursor(&projects[limit - 1], sort_key, sort_direction));
        Ok(ProjectsPage {
            projects,
            next_cursor,
        })
    }

    pub async fn get_project(&self, id: &str) -> anyhow::Result<Option<Project>> {
        let mut tx = self.pool.begin().await?;
        let row = QueryBuilder::<Sqlite>::new(PROJECT_SELECT)
            .push(" WHERE id = ")
            .push_bind(id)
            .build()
            .fetch_optional(&mut *tx)
            .await?;
        let project = match row {
            Some(row) => Some(project_from_row_in_tx(&mut tx, &row).await?),
            None => None,
        };
        tx.commit().await?;
        Ok(project)
    }

    pub async fn create_project(
        &self,
        name: String,
        roots: Vec<ProjectRoot>,
        metadata: BTreeMap<String, String>,
        thread_ids: &[String],
        idempotency_key: &str,
    ) -> anyhow::Result<CreatedProject> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let existing_project_id = sqlx::query_scalar::<_, String>(
            "SELECT project_id FROM project_idempotency_keys WHERE key = ?",
        )
        .bind(idempotency_key)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(existing_project_id) = existing_project_id {
            let row = QueryBuilder::<Sqlite>::new(PROJECT_SELECT)
                .push(" WHERE id = ")
                .push_bind(&existing_project_id)
                .build()
                .fetch_optional(&mut *tx)
                .await?;
            let Some(row) = row else {
                tx.rollback().await?;
                anyhow::bail!("{DELETED_PROJECT_KEY}: {idempotency_key}");
            };
            let project = project_from_row_in_tx(&mut tx, &row).await?;
            tx.commit().await?;
            return Ok(CreatedProject {
                project,
                created: false,
            });
        }
        let id = Uuid::now_v7().to_string();
        let now = chrono::Utc::now().timestamp_millis();
        let position = sqlx::query_scalar::<_, Option<i64>>("SELECT MAX(position) FROM projects")
            .fetch_one(&mut *tx)
            .await?
            .unwrap_or(-1)
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("project position overflow"))?;
        let metadata_json = serde_json::to_string(&metadata)?;
        sqlx::query(
            "INSERT INTO projects (id, name, metadata, position, created_at_ms, updated_at_ms) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&name)
        .bind(&metadata_json)
        .bind(position)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        replace_roots(&mut tx, &id, &roots).await?;
        assign_project_threads(&mut tx, &id, thread_ids).await?;
        sqlx::query(
            "INSERT INTO project_idempotency_keys (key, project_id, created_at_ms) VALUES (?, ?, ?)",
        )
        .bind(idempotency_key)
        .bind(&id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let row = QueryBuilder::<Sqlite>::new(PROJECT_SELECT)
            .push(" WHERE id = ")
            .push_bind(&id)
            .build()
            .fetch_one(&mut *tx)
            .await?;
        let project = project_from_row(&row, roots)?;
        tx.commit().await?;
        Ok(CreatedProject {
            project,
            created: true,
        })
    }

    pub async fn update_project(
        &self,
        id: &str,
        name: Option<String>,
        roots: Option<Vec<ProjectRoot>>,
        metadata: Option<BTreeMap<String, String>>,
    ) -> anyhow::Result<Option<(Project, bool)>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row = QueryBuilder::<Sqlite>::new(PROJECT_SELECT)
            .push(" WHERE id = ")
            .push_bind(id)
            .build()
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            tx.rollback().await?;
            return Ok(None);
        };
        let current = project_from_row_in_tx(&mut tx, &row).await?;
        let next_name = name.unwrap_or_else(|| current.name.clone());
        let next_roots = roots.unwrap_or_else(|| current.roots.clone());
        let next_metadata = metadata.unwrap_or_else(|| current.metadata.clone());
        if next_name == current.name
            && next_roots == current.roots
            && next_metadata == current.metadata
        {
            tx.rollback().await?;
            return Ok(Some((current, false)));
        }
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query("UPDATE projects SET name = ?, metadata = ?, updated_at_ms = ? WHERE id = ?")
            .bind(&next_name)
            .bind(serde_json::to_string(&next_metadata)?)
            .bind(now)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        if next_roots != current.roots {
            replace_roots(&mut tx, id, &next_roots).await?;
        }
        tx.commit().await?;
        Ok(Some((
            Project {
                id: id.to_string(),
                name: next_name,
                roots: next_roots,
                metadata: next_metadata,
                position: current.position,
                created_at_ms: current.created_at_ms,
                updated_at_ms: now,
                recency_at_ms: current.recency_at_ms,
            },
            true,
        )))
    }

    /// Move a project before another project, or append it when no anchor is supplied.
    ///
    /// Returns None when the moved project does not exist and Some(false) for a no-op.
    pub async fn move_project(
        &self,
        project_id: &str,
        before_project_id: Option<&str>,
    ) -> anyhow::Result<Option<bool>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let Some(position) = project_position(&mut tx, project_id).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        if before_project_id == Some(project_id) {
            tx.rollback().await?;
            anyhow::bail!("project {project_id} {CANNOT_BE_MOVED} before itself");
        }
        let current = (position, project_id);
        let destination: (i64, String) = if let Some(before_id) = before_project_id {
            let before_position = project_position(&mut tx, before_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("before {}", project_not_found(&before_id)))?;
            if current > (before_position, before_id) {
                (before_position, before_id.to_string())
            } else {
                // Moving forward takes the anchor's predecessor's slot, not the anchor's slot.
                sqlx::query_as(
                    "SELECT position, id FROM projects WHERE (position, id) < (?, ?) \
                     ORDER BY position DESC, id DESC LIMIT 1",
                )
                .bind(before_position)
                .bind(before_id)
                .fetch_one(&mut *tx)
                .await?
            }
        } else {
            sqlx::query_as("SELECT position, id FROM projects ORDER BY position DESC, id DESC LIMIT 1")
                .fetch_one(&mut *tx)
                .await?
        };
        let (destination_position, destination_id) = destination;
        if destination_id == project_id {
            tx.rollback().await?;
            return Ok(Some(false));
        }

        // Rotate the existing slots in the affected interval. Deletions can leave gaps;
        // a move must not invalidate position anchors by compacting unrelated projects.
        let slots = sqlx::query_as::<_, (i64, String)>(
            "SELECT position, id FROM projects WHERE position BETWEEN ? AND ? \
             ORDER BY position ASC, id ASC",
        )
        .bind(position.min(destination_position))
        .bind(position.max(destination_position))
        .fetch_all(&mut *tx)
        .await?;
        let new_positions = rotated_project_positions(&slots, project_id, &destination_id)?;
        if new_positions
            .windows(2)
            .any(|pair| (pair[0].1, pair[0].0) >= (pair[1].1, pair[1].0))
        {
            // The schema permits tied slots, though project writes do not create
            // them. If ties make the rotation ambiguous, make room for the new
            // order without compacting unrelated gaps.
            let all_slots = sqlx::query_as::<_, (i64, String)>(
                "SELECT position, id FROM projects ORDER BY position ASC, id ASC",
            )
            .fetch_all(&mut *tx)
            .await?;
            let mut new_positions =
                rotated_project_positions(&all_slots, project_id, &destination_id)?;
            separate_conflicting_positions(&mut new_positions);
            write_project_positions(&mut tx, &new_positions).await?;
        } else {
            write_project_positions(&mut tx, &new_positions).await?;
        }
        sqlx::query("UPDATE projects SET updated_at_ms = ? WHERE id = ?")
            .bind(chrono::Utc::now().timestamp_millis())
            .bind(project_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(true))
    }

    pub async fn delete_project(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<(Vec<String>, Vec<String>)>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let exists = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM projects WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        if exists == 0 {
            tx.rollback().await?;
            return Ok(None);
        }
        let active_thread_ids = sqlx::query_scalar::<_, String>(
            "SELECT id FROM threads WHERE project_id = ? AND archived = 0 ORDER BY id ASC",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        let archived_thread_ids = sqlx::query_scalar::<_, String>(
            "SELECT id FROM threads WHERE project_id = ? AND archived = 1 ORDER BY id ASC",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        sqlx::query("UPDATE threads SET project_id = NULL WHERE project_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM projects WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some((active_thread_ids, archived_thread_ids)))
    }
}

async fn project_position(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    id: &str,
) -> anyhow::Result<Option<i64>> {
    Ok(sqlx::query_scalar("SELECT position FROM projects WHERE id = ?")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?)
}

fn rotated_project_positions<'a>(
    slots: &'a [(i64, String)],
    project_id: &str,
    destination_id: &str,
) -> anyhow::Result<Vec<(&'a str, i64)>> {
    let mut ids: Vec<_> = slots.iter().map(|(_, id)| id.as_str()).collect();
    let current_index = ids
        .iter()
        .position(|id| *id == project_id)
        .ok_or_else(|| anyhow::anyhow!("moved project missing from position range"))?;
    let next_index = ids
        .iter()
        .position(|id| *id == destination_id)
        .ok_or_else(|| anyhow::anyhow!("destination project missing from position range"))?;
    let id = ids.remove(current_index);
    ids.insert(next_index, id);
    Ok(ids
        .into_iter()
        .zip(slots.iter().map(|(position, _)| *position))
        .collect())
}

fn separate_conflicting_positions(positions: &mut [(&str, i64)]) {
    // Equal positions are valid only when IDs ascend. Reserve enough space for
    // the remaining strict gaps so that a tie at i64::MAX cannot overflow.
    let mut gaps = positions
        .windows(2)
        .filter(|pair| pair[0].0 > pair[1].0)
        .count() as i64;
    let mut previous = None;
    for (id, position) in positions {
        let minimum = match previous {
            Some((previous_id, previous_position)) if previous_id > *id => {
                gaps -= 1;
                previous_position + 1
            }
            Some((_, previous_position)) => previous_position,
            None => i64::MIN,
        };
        *position = (*position).clamp(minimum, i64::MAX - gaps);
        previous = Some((*id, *position));
    }
}

async fn write_project_positions(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    positions: &[(&str, i64)],
) -> anyhow::Result<()> {
    for chunk in positions.chunks(PROJECT_WRITE_BATCH_SIZE) {
        let mut query = QueryBuilder::new("WITH moved(id, position) AS (");
        query.push_values(chunk.iter().copied(), |mut row, (id, position)| {
            row.push_bind(id).push_bind(position);
        });
        query
            .push(
                ") UPDATE projects SET position = moved.position FROM moved \
                 WHERE projects.id = moved.id AND projects.position <> moved.position",
            )
            .build()
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

async fn assign_project_threads(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    project_id: &str,
    thread_ids: &[String],
) -> anyhow::Result<()> {
    for chunk in thread_ids.chunks(PROJECT_WRITE_BATCH_SIZE) {
        let mut query = QueryBuilder::new("UPDATE threads SET project_id = ");
        query.push_bind(project_id).push(" WHERE id IN (");
        push_project_thread_ids(&mut query, chunk);
        let result = query.build().execute(&mut **tx).await?;
        if result.rows_affected() != chunk.len() as u64 {
            // Direct state callers may repeat IDs. Distinguish repeats from
            // missing IDs, and keep reporting the first missing input in order.
            let mut query = QueryBuilder::new("SELECT id FROM threads WHERE id IN (");
            push_project_thread_ids(&mut query, chunk);
            let existing: HashSet<_> = query
                .build_query_scalar::<String>()
                .fetch_all(&mut **tx)
                .await?
                .into_iter()
                .collect();
            if let Some(thread_id) = chunk.iter().find(|id| !existing.contains(*id)) {
                anyhow::bail!("{}", thread_not_found(thread_id));
            }
        }
    }
    Ok(())
}

fn push_project_thread_ids(query: &mut QueryBuilder<Sqlite>, ids: &[String]) {
    let mut binds = query.separated(", ");
    for id in ids {
        binds.push_bind(id);
    }
    binds.push_unseparated(")");
}

async fn project_from_row_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    row: &sqlx::sqlite::SqliteRow,
) -> anyhow::Result<Project> {
    let id: String = row.try_get("id")?;
    let roots =
        sqlx::query("SELECT path FROM project_roots WHERE project_id = ? ORDER BY position ASC")
            .bind(&id)
            .fetch_all(&mut **tx)
            .await?
            .into_iter()
            .map(|row| {
                Ok(ProjectRoot {
                    path: row.try_get("path")?,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
    project_from_row(row, roots)
}

fn project_from_row(
    row: &sqlx::sqlite::SqliteRow,
    roots: Vec<ProjectRoot>,
) -> anyhow::Result<Project> {
    Ok(Project {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        roots,
        metadata: serde_json::from_str(&row.try_get::<String, _>("metadata")?)?,
        position: row.try_get("position")?,
        created_at_ms: row.try_get("created_at_ms")?,
        updated_at_ms: row.try_get("updated_at_ms")?,
        recency_at_ms: row.try_get("recency_at_ms")?,
    })
}

async fn replace_roots(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    project_id: &str,
    roots: &[ProjectRoot],
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM project_roots WHERE project_id = ?")
        .bind(project_id)
        .execute(&mut **tx)
        .await?;
    let mut position = 0i64;
    for chunk in roots.chunks(PROJECT_WRITE_BATCH_SIZE) {
        let mut query = QueryBuilder::new("INSERT INTO project_roots (project_id, position, path) ");
        query.push_values(chunk, |mut row, root| {
            row.push_bind(project_id)
                .push_bind(position)
                .push_bind(&root.path);
            position += 1;
        });
        query.build().execute(&mut **tx).await?;
    }
    Ok(())
}

fn project_list_query(
    cursor: Option<&str>,
    limit: usize,
    sort_key: ProjectSortKey,
    sort_direction: SortDirection,
) -> anyhow::Result<QueryBuilder<Sqlite>> {
    anyhow::ensure!(limit > 0, "project limit must be positive");
    let query_limit = i64::try_from(limit)?
        .checked_add(/*rhs*/ 1)
        .ok_or_else(|| anyhow::anyhow!("project limit overflow"))?;
    let column = match sort_key {
        ProjectSortKey::Position => "p.position",
        ProjectSortKey::RecencyAt => "p.recency_at_ms",
    };
    let operator = match sort_direction {
        SortDirection::Asc => ">",
        SortDirection::Desc => "<",
    };
    // Recency is referenced by the cursor predicate, null ordering and value
    // ordering. Fence it against SQLite flattening to compute it once per
    // project; position sorting can still use the indexed, non-materialized path.
    let mut query = match sort_key {
        ProjectSortKey::RecencyAt => QueryBuilder::new(
            "WITH project_activity AS MATERIALIZED (\
                 SELECT projects.id, \
                   (SELECT MAX(recency_at_ms) FROM threads \
                    WHERE project_id = projects.id AND archived = 0) AS recency_at_ms \
                 FROM projects\
             ), page AS (SELECT p.id, p.recency_at_ms FROM project_activity p",
        ),
        ProjectSortKey::Position => QueryBuilder::new(
            "WITH page AS (SELECT p.id, p.position FROM projects p",
        ),
    };
    if let Some(cursor) = cursor {
        let (value, id) = parse_project_cursor(cursor, sort_key, sort_direction)?;
        if let Some(value) = value {
            query
                .push(format!(" WHERE ({column} {operator} "))
                .push_bind(value);
            query.push(format!(" OR ({column} = ")).push_bind(value);
            query
                .push(format!(" AND p.id {operator} "))
                .push_bind(id)
                .push(")");
            if sort_key == ProjectSortKey::RecencyAt {
                query.push(" OR p.recency_at_ms IS NULL");
            }
            query.push(")");
        } else {
            query
                .push(format!(
                    " WHERE p.recency_at_ms IS NULL AND p.id {operator} "
                ))
                .push_bind(id);
        }
    }
    push_project_order(&mut query, sort_key, sort_direction);
    query.push(" LIMIT ").push_bind(query_limit);
    query.push(") SELECT projects.*, ");
    match sort_key {
        ProjectSortKey::RecencyAt => query.push("p.recency_at_ms"),
        ProjectSortKey::Position => query.push(
            "(SELECT MAX(recency_at_ms) FROM threads WHERE project_id = p.id AND archived = 0)",
        ),
    };
    query.push(" AS recency_at_ms FROM page p JOIN projects ON projects.id = p.id");
    push_project_order(&mut query, sort_key, sort_direction);
    Ok(query)
}

fn push_project_order(
    query: &mut QueryBuilder<Sqlite>,
    sort_key: ProjectSortKey,
    sort_direction: SortDirection,
) {
    let direction = match sort_direction {
        SortDirection::Asc => "ASC",
        SortDirection::Desc => "DESC",
    };
    query.push(" ORDER BY ");
    match sort_key {
        ProjectSortKey::Position => query.push("p.position"),
        ProjectSortKey::RecencyAt => query.push("p.recency_at_ms IS NULL ASC, p.recency_at_ms"),
    };
    query.push(format!(" {direction}, p.id {direction}"));
}

fn project_cursor(project: &Project, sort_key: ProjectSortKey, direction: SortDirection) -> String {
    if sort_key == ProjectSortKey::Position && direction == SortDirection::Asc {
        // Retain the existing format for clients reconnecting to an older server.
        return format!("{}|{}", project.position, project.id);
    }
    let (key, value) = match sort_key {
        ProjectSortKey::Position => ("position", project.position.to_string()),
        ProjectSortKey::RecencyAt => (
            "recencyAt",
            project
                .recency_at_ms
                .map_or_else(|| "null".to_string(), |value| value.to_string()),
        ),
    };
    let direction = match direction {
        SortDirection::Asc => "asc",
        SortDirection::Desc => "desc",
    };
    format!("v1|{key}|{direction}|{value}|{}", project.id)
}

fn parse_project_cursor(
    cursor: &str,
    sort_key: ProjectSortKey,
    direction: SortDirection,
) -> anyhow::Result<(Option<i64>, String)> {
    let invalid = || anyhow::anyhow!("{INVALID_PROJECT_CURSOR}: malformed or mismatched sort anchor");
    if cursor.len() > 128 {
        return Err(invalid());
    }
    let parts: Vec<_> = cursor.split('|').collect();
    let key = match sort_key {
        ProjectSortKey::Position => "position",
        ProjectSortKey::RecencyAt => "recencyAt",
    };
    let order = match direction {
        SortDirection::Asc => "asc",
        SortDirection::Desc => "desc",
    };
    let (value, id) = match parts.as_slice() {
        [value, id] if sort_key == ProjectSortKey::Position && direction == SortDirection::Asc => {
            (*value, *id)
        }
        ["v1", cursor_key, cursor_order, value, id]
            if *cursor_key == key && *cursor_order == order =>
        {
            (*value, *id)
        }
        _ => return Err(invalid()),
    };
    let value = if value == "null" && sort_key == ProjectSortKey::RecencyAt {
        None
    } else {
        let parsed: i64 = value.parse().map_err(|_| invalid())?;
        if parsed.to_string() != value || sort_key == ProjectSortKey::Position && parsed < 0 {
            return Err(invalid());
        }
        Some(parsed)
    };
    let uuid = Uuid::parse_str(id).map_err(|_| invalid())?;
    if uuid.to_string() != id {
        return Err(invalid());
    }
    Ok((value, id.to_string()))
}

