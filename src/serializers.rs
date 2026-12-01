#[derive(sqlx::FromRow, serde::Serialize, Clone, Debug)]
pub struct CachedFile {
    pub id: i32,
    pub object_id: i32,
    pub object_type: String,
    pub is_normalized: bool,
    pub message_id: i64,
    pub chat_id: i64,
    pub created_at: chrono::DateTime<chrono::Utc>,
    #[serde(skip)]
    pub filename: Option<String>,
    #[serde(skip)]
    pub filename_ascii: Option<String>,
}
