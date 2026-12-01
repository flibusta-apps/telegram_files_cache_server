use crate::{serializers::CachedFile, views::Database};

pub struct CachedFileRepository {
    db: Database,
}

impl CachedFileRepository {
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    pub async fn find_by_object_id_object_type_is_normalized(
        &self,
        object_id: i32,
        object_type: String,
        is_normalized: bool,
    ) -> Result<Option<CachedFile>, sqlx::Error> {
        sqlx::query_as::<_, CachedFile>(
            r#"
            SELECT id, object_id, object_type, is_normalized, message_id, chat_id, created_at,
                   filename, filename_ascii
            FROM cached_files
            WHERE object_id = $1 AND object_type = $2 AND is_normalized = $3"#,
        )
        .bind(object_id)
        .bind(object_type)
        .bind(is_normalized)
        .fetch_optional(&self.db)
        .await
    }

    pub async fn delete_by_object_id_object_type_is_normalized(
        &self,
        object_id: i32,
        object_type: String,
        is_normalized: bool,
    ) -> Result<Option<CachedFile>, sqlx::Error> {
        sqlx::query_as::<_, CachedFile>(
            r#"
            DELETE FROM cached_files
            WHERE object_id = $1 AND object_type = $2 AND is_normalized = $3
            RETURNING id, object_id, object_type, is_normalized, message_id, chat_id, created_at,
                      filename, filename_ascii
            "#,
        )
        .bind(object_id)
        .bind(object_type)
        .bind(is_normalized)
        .fetch_optional(&self.db)
        .await
    }

    /// Deletes exactly the row version that was read. Returns whether a row was deleted.
    pub async fn delete_exact(&self, row: &CachedFile) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            "DELETE FROM cached_files WHERE id = $1 AND chat_id = $2 AND message_id = $3",
            row.id,
            row.chat_id,
            row.message_id
        )
        .execute(&self.db)
        .await?;
        Ok(result.rows_affected() > 0)
    }
}
