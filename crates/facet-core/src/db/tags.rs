use rusqlite::{params, OptionalExtension};
use std::sync::Arc;

use crate::db::groups::name_key;
use crate::db::{is_unique_constraint, Database};
use crate::error::{AppError, AppResult};
use crate::models::group_tag::{Tag, TagPatch};

pub struct TagRepository {
    db: Arc<Database>,
}

impl TagRepository {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    fn decode_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Tag> {
        Ok(Tag {
            id: row.get(0)?,
            name: row.get(1)?,
            color: row.get(2)?,
            created_at: row.get(3)?,
        })
    }

    pub fn list(&self) -> AppResult<Vec<Tag>> {
        self.db.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT id, name, color, created_at FROM tags ORDER BY created_at ASC")?;
            let rows = stmt.query_map([], Self::decode_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn get(&self, id: &str) -> AppResult<Option<Tag>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id, name, color, created_at FROM tags WHERE id = ?1",
                params![id],
                Self::decode_row,
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn find_by_name(&self, name: &str) -> AppResult<Option<Tag>> {
        let key = name_key(name);
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id, name, color, created_at FROM tags WHERE name_key = ?1",
                params![key],
                Self::decode_row,
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn insert(&self, tag: &Tag) -> AppResult<()> {
        let key = name_key(&tag.name);
        self.db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO tags (id, name, name_key, color, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![tag.id, tag.name, key, tag.color, tag.created_at],
            )
            .map_err(|e| {
                if is_unique_constraint(&e) {
                    AppError::conflict(format!("Tag já existe: {}", tag.name))
                } else {
                    AppError::from(e)
                }
            })?;
            Ok(())
        })
    }

    pub fn update(&self, id: &str, patch: &TagPatch) -> AppResult<Tag> {
        self.db.with_tx(|tx| {
            let current = tx
                .query_row(
                    "SELECT id, name, color, created_at FROM tags WHERE id = ?1",
                    params![id],
                    Self::decode_row,
                )
                .optional()?
                .ok_or_else(|| AppError::not_found(format!("Tag não encontrada: {id}")))?;

            let name = patch.name.clone().unwrap_or(current.name);
            let color = patch.color.clone().unwrap_or(current.color);
            let key = name_key(&name);

            tx.execute(
                "UPDATE tags SET name = ?1, name_key = ?2, color = ?3 WHERE id = ?4",
                params![name, key, color, id],
            )
            .map_err(|e| {
                if is_unique_constraint(&e) {
                    AppError::conflict(format!("Tag já existe: {name}"))
                } else {
                    AppError::from(e)
                }
            })?;

            Ok(Tag {
                id: current.id,
                name,
                color,
                created_at: current.created_at,
            })
        })
    }

    pub fn delete(&self, id: &str) -> AppResult<bool> {
        self.db.with_conn(|conn| {
            let changes = conn.execute("DELETE FROM tags WHERE id = ?1", params![id])?;
            Ok(changes > 0)
        })
    }
}
