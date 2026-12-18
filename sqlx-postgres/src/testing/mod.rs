use std::future::Future;
use std::ops::Deref;
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::Duration;

use sha2::{Digest, Sha256};
use sqlx_core::connection::Connection;
use sqlx_core::migrate::Migrator;
use sqlx_core::query_builder::QueryBuilder;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::sql_str::AssertSqlSafe;

use crate::error::Error;
use crate::executor::Executor;
use crate::pool::{Pool, PoolOptions};
use crate::query::query;
use crate::{PgConnectOptions, PgConnection, Postgres};

pub(crate) use sqlx_core::testing::*;

const TEMPLATE_LOCK_KEY: i64 = i64::from_be_bytes(*b"sqlxtmpl");

// Using a blocking `OnceLock` here because the critical sections are short.
static MASTER_POOL: OnceLock<Pool<Postgres>> = OnceLock::new();
// Automatically delete any databases created before the start of the test binary.

impl TestSupport for Postgres {
    fn test_context(
        args: &TestArgs,
    ) -> impl Future<Output = Result<TestContext<Self>, Error>> + Send + '_ {
        test_context(args)
    }

    async fn cleanup_test(db_name: &str) -> Result<(), Error> {
        let mut conn = MASTER_POOL
            .get()
            .expect("cleanup_test() invoked outside `#[sqlx::test]`")
            .acquire()
            .await?;

        do_cleanup(&mut conn, db_name).await
    }

    async fn cleanup_test_dbs() -> Result<Option<usize>, Error> {
        let url = dotenvy::var("DATABASE_URL").expect("DATABASE_URL must be set");

        let mut conn = PgConnection::connect(&url).await?;

        let delete_db_names: Vec<String> = query_scalar("select db_name from _sqlx_test.databases")
            .fetch_all(&mut conn)
            .await?;

        if delete_db_names.is_empty() {
            return Ok(None);
        }

        let mut deleted_db_names = Vec::with_capacity(delete_db_names.len());

        let mut builder = QueryBuilder::new("drop database if exists ");

        for db_name in &delete_db_names {
            builder.push(db_name);

            match builder.build().execute(&mut conn).await {
                Ok(_deleted) => {
                    deleted_db_names.push(db_name);
                }
                // Assume a database error just means the DB is still in use.
                Err(Error::Database(dbe)) => {
                    eprintln!("could not clean test database {db_name:?}: {dbe}")
                }
                // Bubble up other errors
                Err(e) => return Err(e),
            }

            builder.reset();
        }

        query("delete from _sqlx_test.databases where db_name = any($1::text[])")
            .bind(&deleted_db_names)
            .execute(&mut conn)
            .await?;

        let _ = conn.close().await;
        Ok(Some(delete_db_names.len()))
    }

    async fn snapshot(_conn: &mut Self::Connection) -> Result<FixtureSnapshot<Self>, Error> {
        // TODO: I want to get the testing feature out the door so this will have to wait,
        // but I'm keeping the code around for now because I plan to come back to it.
        todo!()
    }
}

async fn test_context(args: &TestArgs) -> Result<TestContext<Postgres>, Error> {
    let url = dotenvy::var("DATABASE_URL").expect("DATABASE_URL must be set");

    let master_opts = PgConnectOptions::from_str(&url).expect("failed to parse DATABASE_URL");

    let pool = PoolOptions::new()
        // Postgres' normal connection limit is 100 plus 3 superuser connections
        // We don't want to use the whole cap and there may be fuzziness here due to
        // concurrently running tests anyway.
        .max_connections(20)
        // Immediately close master connections. Tokio's I/O streams don't like hopping runtimes.
        .after_release(|_conn, _| Box::pin(async move { Ok(false) }))
        .connect_lazy_with(master_opts);

    let master_pool = match once_lock_try_insert_polyfill(&MASTER_POOL, pool) {
        Ok(inserted) => inserted,
        Err((existing, pool)) => {
            // Sanity checks.
            assert_eq!(
                existing.connect_options().host,
                pool.connect_options().host,
                "DATABASE_URL changed at runtime, host differs"
            );

            assert_eq!(
                existing.connect_options().database,
                pool.connect_options().database,
                "DATABASE_URL changed at runtime, database differs"
            );

            existing
        }
    };

    let mut conn = master_pool.acquire().await?;

    // language=PostgreSQL
    conn.execute(
        // Explicit lock avoids this latent bug: https://stackoverflow.com/a/29908840
        // I couldn't find a bug on the mailing list for `CREATE SCHEMA` specifically,
        // but a clearly related bug with `CREATE TABLE` has been known since 2007:
        // https://www.postgresql.org/message-id/200710222037.l9MKbCJZ098744%40wwwmaster.postgresql.org
        // magic constant 8318549251334697844 is just 8 ascii bytes 'sqlxtest'.
        r#"
        select pg_advisory_xact_lock(8318549251334697844);

        create schema if not exists _sqlx_test;

        create table if not exists _sqlx_test.databases (
            db_name text primary key,
            test_path text not null,
            created_at timestamptz not null default now()
        );

        create index if not exists databases_created_at 
            on _sqlx_test.databases(created_at);

        create sequence if not exists _sqlx_test.database_ids;
    "#,
    )
    .await?;

    let db_name = Postgres::db_name(args);
    do_cleanup(&mut conn, &db_name).await?;

    query(
        r#"
            insert into _sqlx_test.databases(db_name, test_path) values ($1, $2)
        "#,
    )
    .bind(&db_name)
    .bind(args.test_path)
    .execute(&mut *conn)
    .await?;

    match args.migrator {
        Some(migrator) if args.use_template_db => {
            // Building a template can take a while, so don't hold a pool connection meanwhile.
            drop(conn);
            create_from_migrated_template(&master_pool.connect_options(), migrator, &db_name)
                .await?;
        }
        _ => {
            let create_command = format!("create database {db_name:?}");
            debug_assert!(create_command.starts_with("create database \""));
            conn.execute(AssertSqlSafe(create_command)).await?;
        }
    }

    Ok(TestContext {
        pool_opts: PoolOptions::new()
            // Don't allow a single test to take all the connections.
            // Most tests shouldn't require more than 5 connections concurrently,
            // or else they're likely doing too much in one test.
            .max_connections(5)
            // Close connections ASAP if left in the idle queue.
            .idle_timeout(Some(Duration::from_secs(1)))
            .parent(master_pool.clone()),
        connect_opts: master_pool
            .connect_options()
            .deref()
            .clone()
            .database(&db_name),
        db_name,
    })
}

/// Creates the test database as a copy of a template database with the migrator's migrations
/// applied, building the template if it does not exist yet.
async fn create_from_migrated_template(
    master_opts: &PgConnectOptions,
    migrator: &Migrator,
    db_name: &str,
) -> Result<(), Error> {
    // Templates are named per database, because advisory locks only cover the current database, and
    // per migrations table, so that a new version of the migrations replaces the template of the old.
    let mut migrations_table = Sha256::new();
    migrations_table.update(master_opts.get_database().unwrap_or_default());
    migrations_table.update(&*migrator.table_name);
    let mut migrations = Sha256::new();
    for migration in migrator.iter() {
        migrations.update(migration.version.to_le_bytes());
        migrations.update(&*migration.checksum);
    }
    let prefix = format!(
        "_sqlx_template_{}_",
        hex::encode(&migrations_table.finalize()[..8])
    );
    let template_name = format!("{prefix}{}", hex::encode(&migrations.finalize()[..15]));

    let mut conn = PgConnection::connect_with(master_opts).await?;

    // Copies hold the lock shared and builds hold it exclusively,
    // so a build never drops a template while it is being copied.
    loop {
        advisory_lock(&mut conn, "pg_advisory_lock_shared").await?;
        if template_exists(&mut conn, &template_name).await? {
            break;
        }
        advisory_lock(&mut conn, "pg_advisory_unlock_shared").await?;

        advisory_lock(&mut conn, "pg_advisory_lock").await?;
        if !template_exists(&mut conn, &template_name).await? {
            build_template(&mut conn, master_opts, migrator, &prefix, &template_name).await?;
        }
        advisory_lock(&mut conn, "pg_advisory_unlock").await?;
    }

    conn.execute(AssertSqlSafe(format!(
        "create database {db_name:?} template {template_name:?}"
    )))
    .await?;

    // Closing the connection releases the shared lock.
    conn.close().await?;

    Ok(())
}

async fn build_template(
    conn: &mut PgConnection,
    master_opts: &PgConnectOptions,
    migrator: &Migrator,
    prefix: &str,
    template_name: &str,
) -> Result<(), Error> {
    // Templates of earlier versions of these migrations, and any unfinished build of this one.
    let replaced: Vec<String> =
        query_scalar("select datname from pg_database where starts_with(datname, $1)")
            .bind(prefix)
            .fetch_all(&mut *conn)
            .await?;
    for name in replaced {
        conn.execute(AssertSqlSafe(format!(
            "alter database {name:?} with is_template false"
        )))
        .await?;
        conn.execute(AssertSqlSafe(format!("drop database {name:?}")))
            .await?;
    }

    conn.execute(AssertSqlSafe(format!("create database {template_name:?}")))
        .await?;

    let mut template_conn =
        PgConnection::connect_with(&master_opts.clone().database(template_name)).await?;
    migrator.run_direct(None, &mut template_conn, false).await?;
    template_conn.close().await?;

    // Copying a database fails while any session is connected to it.
    conn.execute(AssertSqlSafe(format!(
        "alter database {template_name:?} with is_template true allow_connections false"
    )))
    .await?;

    Ok(())
}

async fn template_exists(conn: &mut PgConnection, template_name: &str) -> Result<bool, Error> {
    query_scalar("select exists(select 1 from pg_database where datname = $1 and datistemplate)")
        .bind(template_name)
        .fetch_one(conn)
        .await
}

async fn advisory_lock(conn: &mut PgConnection, function: &str) -> Result<(), Error> {
    query(AssertSqlSafe(format!("select {function}($1)")))
        .bind(TEMPLATE_LOCK_KEY)
        .execute(conn)
        .await?;
    Ok(())
}

async fn do_cleanup(conn: &mut PgConnection, db_name: &str) -> Result<(), Error> {
    let delete_db_command = format!("drop database if exists {db_name:?};");
    conn.execute(AssertSqlSafe(delete_db_command)).await?;
    query("delete from _sqlx_test.databases where db_name = $1::text")
        .bind(db_name)
        .execute(&mut *conn)
        .await?;

    Ok(())
}

fn once_lock_try_insert_polyfill<T>(this: &OnceLock<T>, value: T) -> Result<&T, (&T, T)> {
    let mut value = Some(value);
    let res = this.get_or_init(|| value.take().unwrap());
    match value {
        None => Ok(res),
        Some(value) => Err((res, value)),
    }
}
