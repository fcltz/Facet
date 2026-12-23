use rusqlite::{params, OptionalExtension};
use std::sync::Arc;

use crate::db::{is_unique_constraint, Database};
use crate::error::{AppError, AppResult};
use crate::models::group_tag::{Group, GroupPatch};

pub fn name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

pub struct GroupRepository {
    db: Arc<Database>,
}

impl GroupRepository {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    fn decode_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Group> {
        Ok(Group {
            id: row.get(0)?,
            name: row.get(1)?,
            color: row.get(2)?,
            sort_order: row.get(3)?,
            created_at: row.get(4)?,
            updated_at: row.get(5)?,
        })
    }

    pub fn list(&self) -> AppResult<Vec<Group>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, color, sort_order, created_at, updated_at FROM groups ORDER BY sort_order ASC, created_at ASC",
            )?;
            let rows = stmt.query_map([], Self::decode_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn get(&self, id: &str) -> AppResult<Option<Group>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id, name, color, sort_order, created_at, updated_at FROM groups WHERE id = ?1",
                params![id],
                Self::decode_row,
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn find_by_name(&self, name: &str) -> AppResult<Option<Group>> {
        let key = name_key(name);
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id, name, color, sort_order, created_at, updated_at FROM groups WHERE name_key = ?1",
                params![key],
                Self::decode_row,
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn insert(&self, group: &Group) -> AppResult<()> {
        let key = name_key(&group.name);
        self.db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO groups (id, name, name_key, color, sort_order, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    group.id,
                    group.name,
                    key,
                    group.color,
                    group.sort_order,
                    group.created_at,
                    group.updated_at
                ],
            )
            .map_err(|e| {
                if is_unique_constraint(&e) {
                    AppError::conflict(format!("Grupo já existe: {}", group.name))
                } else {
                    AppError::from(e)
                }
            })?;
            Ok(())
        })
    }

    pub fn update(&self, id: &str, patch: &GroupPatch, updated_at: i64) -> AppResult<Group> {
        self.db.with_tx(|tx| {
            let current = tx
                .query_row(
                    "SELECT id, name, color, sort_order, created_at, updated_at FROM groups WHERE id = ?1",
                    params![id],
                    Self::decode_row,
                )
                .optional()?
                .ok_or_else(|| AppError::not_found(format!("Grupo não encontrado: {id}")))?;

            let name = patch.name.clone().unwrap_or(current.name);
            let color = patch.color.clone().unwrap_or(current.color);
            let sort_order = patch.sort_order.unwrap_or(current.sort_order);
            let next_updated_at = patch.updated_at.unwrap_or(updated_at);
            let key = name_key(&name);

            tx.execute(
                "UPDATE groups SET name = ?1, name_key = ?2, color = ?3, sort_order = ?4, updated_at = ?5 WHERE id = ?6",
                params![name, key, color, sort_order, next_updated_at, id],
            )
            .map_err(|e| {
                if is_unique_constraint(&e) {
                    AppError::conflict(format!("Grupo já existe: {name}"))
                } else {
                    AppError::from(e)
                }
            })?;

            Ok(Group {
                id: current.id,
                name,
                color,
                sort_order,
                created_at: current.created_at,
                updated_at: next_updated_at,
            })
        })
    }

    pub fn delete(&self, id: &str) -> AppResult<bool> {
        self.db.with_conn(|conn| {
            let changes = conn.execute("DELETE FROM groups WHERE id = ?1", params![id])?;
            Ok(changes > 0)
        })
    }
}
