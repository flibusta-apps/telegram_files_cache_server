use crate::config::CONFIG;

use sqlx::{
    migrate::{Migrate, MigrateError, Migrator},
    postgres::{PgConnectOptions, PgPoolOptions},
    Connection, PgConnection, PgPool,
};

pub async fn get_pg_pool() -> PgPool {
    let mut options = PgConnectOptions::new()
        .host(&CONFIG.postgres_host)
        .port(CONFIG.postgres_port)
        .username(&CONFIG.postgres_user)
        .password(&CONFIG.postgres_password)
        .database(&CONFIG.postgres_db)
        .ssl_mode(CONFIG.postgres_sslmode)
        .application_name("telegram_files_cache_server");
    if let Some(path) = &CONFIG.postgres_sslrootcert {
        options = options.ssl_root_cert(path);
    }

    PgPoolOptions::new()
        .max_connections(CONFIG.db_max_connections)
        .acquire_timeout(std::time::Duration::from_secs(
            CONFIG.db_acquire_timeout_secs,
        ))
        .connect_with(options)
        .await
        .unwrap()
}

const CACHED_FILES_VERSION: i64 = 20260116094605;
const REWRITTEN_CHECKSUM: &str = "c99c2ea37edcd60cd31f57b87f9b2d2cf9b2b10ad6ffeb6823415c01356afdac349ded27d2775c74df460f2635640bf0";
static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

pub async fn run_migrations(pool: &PgPool) -> Result<(), MigrateError> {
    let mut conn = pool.acquire().await?;
    // Keep the same SQLx advisory lock across the repair and migration run. Close
    // this startup connection on failure/cancellation so it cannot retain the lock.
    conn.close_on_drop();
    Migrate::lock(&mut *conn).await?;
    repair_cached_files_checksum(&mut conn).await?;
    let mut migrator = Migrator {
        migrations: MIGRATOR.migrations.clone(),
        ..Migrator::DEFAULT
    };
    migrator.set_locking(false); // The lock is already held; checksums are still validated.
    migrator.run(&mut *conn).await?;
    Migrate::unlock(&mut *conn).await?;
    Ok(())
}

async fn repair_cached_files_checksum(conn: &mut PgConnection) -> Result<(), MigrateError> {
    let mut tx = conn.begin().await?;
    let has_history: bool =
        sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await?;
    if !has_history {
        return Ok(tx.commit().await?);
    }
    let needs_repair = sqlx::query_scalar::<_, bool>(
        "SELECT success FROM _sqlx_migrations
         WHERE version = $1 AND checksum = decode($2, 'hex') FOR UPDATE",
    )
    .bind(CACHED_FILES_VERSION)
    .bind(REWRITTEN_CHECKSUM)
    .fetch_optional(&mut *tx)
    .await?
        == Some(true);

    if needs_repair {
        // b50335f moved CREATE SEQUENCE before CREATE TABLE without changing the
        // resulting schema. Only repair that released checksum and only after
        // checking the base columns, ID sequence, and surviving unique constraints.
        let schema_matches: bool = sqlx::query_scalar(
            "WITH expected(name, typ) AS (VALUES
                 ('id', 'integer'), ('object_id', 'integer'),
                 ('object_type', 'character varying(8)'),
                 ('message_id', 'bigint'), ('chat_id', 'bigint')
             ), columns AS (
                 SELECT * FROM pg_attribute WHERE attrelid = to_regclass('cached_files')
                      AND attnum > 0 AND NOT attisdropped
             ), constraints AS (
                 SELECT pg_get_constraintdef(oid) AS definition FROM pg_constraint
                 WHERE conrelid = to_regclass('cached_files') AND convalidated
             )
             SELECT NOT EXISTS (
                 SELECT FROM expected e WHERE NOT EXISTS (
                     SELECT FROM columns c WHERE c.attname::text = e.name AND c.attnotnull
                         AND format_type(c.atttypid, c.atttypmod) = e.typ
                 )
             ) AND EXISTS (
                 SELECT FROM columns c JOIN pg_attrdef d
                     ON d.adrelid = c.attrelid AND d.adnum = c.attnum
                 WHERE c.attname = 'id'
                     AND to_regclass(pg_get_serial_sequence('cached_files', 'id'))
                         = to_regclass('cached_files_id_seq')
                     AND pg_get_expr(d.adbin, d.adrelid)
                         = format('nextval(%L::regclass)', to_regclass('cached_files_id_seq')::text)
             ) AND EXISTS (SELECT FROM constraints WHERE definition = 'PRIMARY KEY (id)')
               AND EXISTS (SELECT FROM constraints WHERE definition = 'UNIQUE (message_id, chat_id)')
               AND EXISTS (SELECT FROM constraints WHERE definition = CASE
                   WHEN EXISTS (SELECT FROM columns WHERE attname = 'is_normalized')
                   THEN 'UNIQUE (object_id, object_type, is_normalized)'
                   ELSE 'UNIQUE (object_id, object_type)' END)",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !schema_matches {
            tracing::error!(
                version = CACHED_FILES_VERSION,
                "Refusing checksum repair: cached_files schema does not match"
            );
            return Err(MigrateError::VersionMismatch(CACHED_FILES_VERSION));
        }

        let restored = MIGRATOR
            .iter()
            .find(|m| m.version == CACHED_FILES_VERSION)
            .expect("historical cached_files migration is embedded");
        sqlx::query(
            "UPDATE _sqlx_migrations SET checksum = $3
             WHERE version = $1 AND checksum = decode($2, 'hex') AND success",
        )
        .bind(CACHED_FILES_VERSION)
        .bind(REWRITTEN_CHECKSUM)
        .bind(restored.checksum.as_ref())
        .execute(&mut *tx)
        .await?;
        tracing::info!(
            version = CACHED_FILES_VERSION,
            "Repaired checksum of rewritten cached_files migration"
        );
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_migration_has_original_checksum_and_sequence_runs_first() {
        let mut migrations = MIGRATOR.iter();
        assert_eq!(migrations.next().unwrap().version, 20260116094604);
        let original = migrations.next().unwrap();
        assert_eq!(original.version, CACHED_FILES_VERSION);
        let checksum: String = original
            .checksum
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(checksum, "0e6eeab30a5e7b691f6bdff84f390b595a47af7df85bdc3e705f61ee209bf586cfe42c62c2333256657f111f86b86c09");
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "requires disposable Postgres with CREATE DATABASE permission"]
    async fn startup_repairs_only_the_known_checksum(pool: PgPool) {
        let set_checksum = |checksum: &'static str| {
            sqlx::query(
                "UPDATE _sqlx_migrations SET checksum = decode($1, 'hex') WHERE version = $2",
            )
            .bind(checksum)
            .bind(CACHED_FILES_VERSION)
            .execute(&pool)
        };
        run_migrations(&pool).await.unwrap(); // Original checksum.
        set_checksum(REWRITTEN_CHECKSUM).await.unwrap();
        run_migrations(&pool).await.unwrap(); // Known rewrite, with valid schema.
        set_checksum("00").await.unwrap();
        assert!(matches!(
            run_migrations(&pool).await,
            Err(MigrateError::VersionMismatch(CACHED_FILES_VERSION))
        ));
    }
}
