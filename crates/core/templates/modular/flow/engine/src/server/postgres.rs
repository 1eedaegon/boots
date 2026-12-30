//! Keeps everything in PostgreSQL: documents, events, and what was used.

use std::collections::HashSet;
use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgConnection, PgPool, PgPoolOptions, PgRow};
use sqlx::{AssertSqlSafe, Connection, QueryBuilder, Row, raw_sql};

use serde_json::Value;

use crate::engine::new_id;
use crate::store::{Batch, Doc, Event, Key, Listed, Store, StoreError, Stored, Told};
use crate::usage::{HOUR_MS, Usage, UsageHour};

/// Any number that says "these tables", so that two processes that start
/// together make them once.
const MAKING: i64 = 0x666c_6f77;
/// Any other. Who writes events shares it, who reads them all has it alone: so
/// none with a lower `seq` is still to come when one is read.
const TELLING: i64 = MAKING + 1;
/// Any other, with what `ALONE` adds. Who adds up what was used has it, so the hours change in
/// the order of `changed`.
const ADDING: i64 = MAKING + 2;
/// How many connections a process opens at most, unless it is told.
pub(super) const CONNECTIONS: u32 = 10;
/// How long a connection has to answer before it is used. One may have died unnoticed while the
/// process was stopped, as it is between requests in some places.
const ALIVE: Duration = Duration::from_secs(1);

const TABLES: &str = r#"
create table if not exists flow_docs (
    kind text collate "C" not null,
    id text collate "C" not null,
    version bigint not null,
    owner text not null,
    body jsonb,
    due_at bigint,
    primary key (kind, id)
);
create index if not exists flow_docs_owned on flow_docs (kind, owner, id) where body is not null;
create index if not exists flow_docs_having on flow_docs using gin (body jsonb_path_ops) where left(kind, 1) <> '_';
create index if not exists flow_docs_due on flow_docs (due_at) where due_at is not null;
create table if not exists flow_events (
    seq bigint generated always as identity primary key,
    at bigint not null,
    name text not null,
    kind text not null,
    id text not null,
    by text not null,
    run text,
    data jsonb not null
);
create index if not exists flow_events_of on flow_events (kind, id, seq);
create table if not exists flow_usage (
    owner text collate "C" not null,
    key text collate "C" not null,
    metric text collate "C" not null,
    amount bigint not null,
    at bigint not null,
    added_at bigint,
    primary key (owner, key)
);
create index if not exists flow_usage_new on flow_usage (owner, metric, at) where added_at is null;
create sequence if not exists flow_usage_changes;
create table if not exists flow_usage_hours (
    owner text collate "C" not null,
    metric text collate "C" not null,
    hour bigint not null,
    amount numeric not null,
    changed bigint not null,
    primary key (owner, metric, hour)
);
create index if not exists flow_usage_changed on flow_usage_hours (changed);
-- Supabase lets whoever has the public key, as `anon`, at tables without row security. It does not
-- hold their owner, who we are. Asked for once, as it waits for everyone at the table to be done.
do $$ begin
    if exists (select from pg_roles where rolname = 'anon')
        and exists (select from pg_class where oid = 'flow_usage_hours'::regclass and not relrowsecurity) then
        alter table flow_docs enable row level security;
        alter table flow_events enable row level security;
        alter table flow_usage enable row level security;
        alter table flow_usage_hours enable row level security;
    end if;
end $$;
"#;

/// One statement, so one trip. What was read is locked for others to read, what
/// is written is locked whole, each only if it still has its version; nobody
/// waits for a lock, as whoever holds it is about to change that version. If
/// something new turns out to be there already, dividing by zero takes it all back.
const COMMIT: &str = r"
with shared as materialized (
    select 1 from unnest($1::text[], $2::text[], $3::bigint[]) as e(kind, id, version)
    join flow_docs d on d.kind = e.kind and d.id = e.id and d.version = e.version
    for share of d skip locked
), taken as materialized (
    select 1 from unnest($4::text[], $5::text[], $6::bigint[]) as e(kind, id, version)
    join flow_docs d on d.kind = e.kind and d.id = e.id and d.version = e.version
    for update of d skip locked
), held as materialized (
    select (select count(*) from shared) = cardinality($1::text[])
        and (select count(*) from taken) = cardinality($4::text[]) as ok
), put as (
    insert into flow_docs (kind, id, version, owner, body, due_at)
    select p.* from unnest($7::text[], $8::text[], $9::bigint[], $10::text[], $11::jsonb[], $12::bigint[])
        as p(kind, id, version, owner, body, due_at), held
    where held.ok
    order by p.kind, p.id
    on conflict (kind, id) do update set
        version = excluded.version, owner = excluded.owner, body = excluded.body, due_at = excluded.due_at
    where flow_docs.version = greatest(excluded.version - 1, 0)
    returning 1
), telling as materialized (
    select pg_advisory_xact_lock_shared($20) from held where held.ok and cardinality($13::bigint[]) > 0
), told as (
    insert into flow_events (at, name, kind, id, by, run, data)
    select t.at, t.name, t.kind, t.id, t.by, t.run, t.data
    from unnest($13::bigint[], $14::text[], $15::text[], $16::text[], $17::text[], $18::text[], $19::jsonb[])
        with ordinality as t(at, name, kind, id, by, run, data, nth), telling
    order by t.nth
)
select held.ok and 1 / (case when (select count(*) from put) = cardinality($7::text[]) then 1 else 0 end) = 1
from held";

/// In the order of their keys, so that two servers that write the same ones do not wait for each other.
const RECORD: &str = r"
insert into flow_usage (owner, key, metric, amount, at)
select * from unnest($1::text[], $2::text[], $3::text[], $4::bigint[], $5::bigint[]) as u(owner, key, metric, amount, at)
order by u.owner, u.key
on conflict (owner, key) do nothing
returning owner, key";

/// For these tables only: another app may be in another schema of the same database.
const ALONE: &str = "select pg_try_advisory_xact_lock($1 + 'flow_usage'::regclass::oid::bigint)";

const ADD_UP: &str = r"
with taken as materialized (
    select owner, key from flow_usage where added_at is null limit $1 for update
), added as (
    update flow_usage u set added_at = $3 from taken t where u.owner = t.owner and u.key = t.key
    returning u.owner, u.metric, u.at, u.amount
), sums as (
    select owner, metric, at - at % $2 as hour, sum(amount) as amount from added group by 1, 2, 3
), put as (
    insert into flow_usage_hours (owner, metric, hour, amount, changed)
    select owner, metric, hour, amount, nextval('flow_usage_changes') from sums
    on conflict (owner, metric, hour) do update set
        amount = flow_usage_hours.amount + excluded.amount, changed = excluded.changed
)
select count(*) from added";

/// One statement, so that a record is seen either as such or in its hour.
const USED: &str = r"
select least(coalesce(sum(amount), 0), 9223372036854775807)::bigint from (
    select amount from flow_usage_hours where owner = $1 and metric = $2 and hour >= $3
    union all
    select amount from flow_usage where owner = $1 and metric = $2 and at >= $3 and added_at is null
) as used";

pub(super) struct Postgres(PgPool);

impl From<sqlx::Error> for StoreError {
    fn from(error: sqlx::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

/// Whether `error` says that others were at the same rows, not that anything is wrong.
fn raced(error: &sqlx::Error) -> bool {
    let code = error.as_database_error().and_then(|error| error.code());
    // Division by zero, as COMMIT does; serialization failure, deadlock.
    code.is_some_and(|code| ["22012", "40001", "40P01"].contains(&code.as_ref()))
}

impl Postgres {
    pub async fn connect(url: &str, connections: u32) -> Result<Self, StoreError> {
        Self::open(url.parse()?, connections).await
    }

    /// Connects to a new schema of the database at `url`.
    pub async fn connect_apart(url: &str) -> Result<Self, StoreError> {
        let to: PgConnectOptions = url.parse()?;
        let schema = format!("test_{}", new_id(0));
        let mut connection = PgConnection::connect_with(&to).await?;
        raw_sql(AssertSqlSafe(format!("create schema {schema}"))).execute(&mut connection).await?;
        Self::open(to.options([("search_path", schema)]), CONNECTIONS).await
    }

    async fn open(to: PgConnectOptions, connections: u32) -> Result<Self, StoreError> {
        let pool = PgPoolOptions::new()
            .max_connections(connections)
            // The pool's own test waits for as long as a request may take. An error, unlike `false`,
            // drops the connection without a goodbye, which would wait as well.
            .test_before_acquire(false)
            .before_acquire(|connection, _| {
                Box::pin(async {
                    let answered = tokio::time::timeout(ALIVE, connection.ping()).await;
                    answered.map_err(|_| sqlx::Error::PoolTimedOut)?.map(|()| true)
                })
            })
            .connect_with(to)
            .await?;
        let mut making = pool.begin().await?;
        sqlx::query("select pg_advisory_xact_lock($1)").bind(MAKING).execute(&mut *making).await?;
        raw_sql(TABLES).execute(&mut *making).await?;
        making.commit().await?;
        Ok(Self(pool))
    }
}

/// The kinds, ids and versions of `expected`, each on its own.
fn unzip(expected: Vec<(Key, i64)>) -> ((Vec<String>, Vec<String>), Vec<i64>) {
    expected.into_iter().map(|(key, version)| ((key.kind, key.id), version)).unzip()
}

fn doc(row: &PgRow) -> Result<Doc, sqlx::Error> {
    Ok(Doc {
        version: row.try_get("version")?,
        owner: row.try_get("owner")?,
        body: row.try_get("body")?,
        due_at: row.try_get("due_at")?,
    })
}

impl Store for Postgres {
    fn get<'a>(&'a self, keys: &'a [Key]) -> Stored<'a, Vec<Doc>> {
        Box::pin(async move {
            let kinds: Vec<&str> = keys.iter().map(|key| key.kind.as_str()).collect();
            let ids: Vec<&str> = keys.iter().map(|key| key.id.as_str()).collect();
            let rows = sqlx::query(
                "select coalesce(d.version, 0) as version, coalesce(d.owner, '') as owner, d.body, d.due_at
                 from unnest($1::text[], $2::text[]) with ordinality as k(kind, id, nth)
                 left join flow_docs d on d.kind = k.kind and d.id = k.id order by k.nth",
            )
            .bind(&kinds)
            .bind(&ids)
            .fetch_all(&self.0)
            .await?;
            Ok(rows.iter().map(doc).collect::<Result<_, _>>()?)
        })
    }

    fn commit(&self, batch: Batch) -> Stored<'_, bool> {
        Box::pin(async move {
            let Batch { expect, mut put, events } = batch;
            let writes: HashSet<Key> = put.iter().map(|(key, _)| key.clone()).collect();
            let (there, not_there): (Vec<_>, Vec<_>) = expect.into_iter().partition(|(_, version)| *version > 0);
            // What was read and was not there is kept as such, so that it can be locked.
            let nothing = not_there.into_iter().filter(|(key, _)| !writes.contains(key));
            put.extend(nothing.map(|(key, _)| (key, Doc::default())));
            let (taken, shared): (Vec<_>, Vec<_>) = there.into_iter().partition(|(key, _)| writes.contains(key));
            let (put_keys, docs): (Vec<Key>, Vec<Doc>) = put.into_iter().unzip();
            let ((shared, shared_versions), (taken, taken_versions)) = (unzip(shared), unzip(taken));
            let done = sqlx::query_scalar::<_, bool>(COMMIT)
                .bind(shared.0)
                .bind(shared.1)
                .bind(shared_versions)
                .bind(taken.0)
                .bind(taken.1)
                .bind(taken_versions)
                .bind(put_keys.iter().map(|key| key.kind.clone()).collect::<Vec<_>>())
                .bind(put_keys.iter().map(|key| key.id.clone()).collect::<Vec<_>>())
                .bind(docs.iter().map(|doc| doc.version).collect::<Vec<_>>())
                .bind(docs.iter().map(|doc| doc.owner.clone()).collect::<Vec<_>>())
                .bind(docs.iter().map(|doc| doc.body.clone()).collect::<Vec<_>>())
                .bind(docs.iter().map(|doc| doc.due_at).collect::<Vec<_>>())
                .bind(events.iter().map(|event| event.at).collect::<Vec<_>>())
                .bind(events.iter().map(|event| event.name.clone()).collect::<Vec<_>>())
                .bind(events.iter().map(|event| event.kind.clone()).collect::<Vec<_>>())
                .bind(events.iter().map(|event| event.id.clone()).collect::<Vec<_>>())
                .bind(events.iter().map(|event| event.by.clone()).collect::<Vec<_>>())
                .bind(events.iter().map(|event| event.run.clone()).collect::<Vec<_>>())
                .bind(events.iter().map(|event| event.data.clone()).collect::<Vec<_>>())
                .bind(TELLING)
                .fetch_one(&self.0)
                .await;
            match done {
                Err(error) if raced(&error) => Ok(false),
                done => Ok(done?),
            }
        })
    }

    fn list<'a>(&'a self, of: Listed<'a>) -> Stored<'a, Vec<(String, Doc)>> {
        Box::pin(async move {
            // Only what is asked for is in the statement, so that each is planned for the index it needs.
            let mut sql = QueryBuilder::new(
                "select id, version, owner, body, due_at from flow_docs where body is not null and kind = ",
            );
            sql.push_bind(of.kind);
            if let Some(owner) = of.owner {
                sql.push(" and owner = ").push_bind(owner);
            }
            if let Some(having) = of.having {
                sql.push(" and left(kind, 1) <> '_' and body @> ").push_bind(Value::Object(having.clone()));
            }
            if let Some(before) = of.before {
                sql.push(" and id < ").push_bind(before);
            }
            sql.push(" order by id desc limit ").push_bind(of.limit);
            let rows = sql.build().fetch_all(&self.0).await?;
            Ok(rows.iter().map(|row| Ok((row.try_get("id")?, doc(row)?))).collect::<Result<_, sqlx::Error>>()?)
        })
    }

    fn due(&self, now: i64, limit: i64) -> Stored<'_, Vec<String>> {
        Box::pin(async move {
            let rows = sqlx::query("select id from flow_docs where due_at <= $1 order by due_at limit $2")
                .bind(now)
                .bind(limit)
                .fetch_all(&self.0)
                .await?;
            Ok(rows.iter().map(|row| row.try_get("id")).collect::<Result<_, _>>()?)
        })
    }

    fn events(&self, told: Told) -> Stored<'_, Vec<Event>> {
        Box::pin(async move {
            let sql = match told.of {
                Some(_) => "select * from flow_events where seq > $1 and kind = $3 and id = $4 order by seq limit $2",
                None => "select * from flow_events where seq > $1 order by seq limit $2",
            };
            let query = sqlx::query(sql).bind(told.after).bind(told.limit);
            let query = if let Some(key) = &told.of { query.bind(&key.kind).bind(&key.id) } else { query };
            let mut reading = self.0.begin().await?;
            if told.of.is_none() {
                sqlx::query("select pg_advisory_xact_lock($1)").bind(TELLING).execute(&mut *reading).await?;
            }
            let rows = query.fetch_all(&mut *reading).await?;
            reading.commit().await?;
            let event = |row: &PgRow| {
                Ok(Event {
                    seq: row.try_get("seq")?,
                    at: row.try_get("at")?,
                    name: row.try_get("name")?,
                    kind: row.try_get("kind")?,
                    id: row.try_get("id")?,
                    by: row.try_get("by")?,
                    run: row.try_get("run")?,
                    data: row.try_get("data")?,
                })
            };
            Ok(rows.iter().map(event).collect::<Result<_, sqlx::Error>>()?)
        })
    }

    fn record(&self, usages: Vec<Usage>) -> Stored<'_, Vec<bool>> {
        Box::pin(async move {
            let text = |of: fn(&Usage) -> &String| usages.iter().map(|one| of(one).clone()).collect::<Vec<_>>();
            let rows = sqlx::query(RECORD)
                .bind(text(|one| &one.owner))
                .bind(text(|one| &one.key))
                .bind(text(|one| &one.metric))
                .bind(usages.iter().map(|one| one.amount).collect::<Vec<_>>())
                .bind(usages.iter().map(|one| one.at.unwrap_or_default()).collect::<Vec<_>>())
                .fetch_all(&self.0)
                .await?;
            let new = rows.iter().map(|row| Ok((row.try_get("owner")?, row.try_get("key")?)));
            let mut new: HashSet<(String, String)> = new.collect::<Result<_, sqlx::Error>>()?;
            // Of two with one key that came together, one is new.
            Ok(usages.into_iter().map(|one| new.remove(&(one.owner, one.key))).collect())
        })
    }

    fn add_up(&self, now: i64, limit: i64) -> Stored<'_, i64> {
        Box::pin(async move {
            let mut adding = self.0.begin().await?;
            let alone = sqlx::query_scalar::<_, bool>(ALONE).bind(ADDING);
            if !alone.fetch_one(&mut *adding).await? {
                return Ok(0);
            }
            let count = sqlx::query_scalar(ADD_UP).bind(limit).bind(HOUR_MS).bind(now).fetch_one(&mut *adding).await?;
            adding.commit().await?;
            Ok(count)
        })
    }

    fn used<'a>(&'a self, owner: &'a str, metric: &'a str, since: i64) -> Stored<'a, i64> {
        let used = sqlx::query_scalar(USED).bind(owner).bind(metric).bind(since - since % HOUR_MS);
        Box::pin(async move { Ok(used.fetch_one(&self.0).await?) })
    }

    fn hours(&self, changed: i64, limit: i64) -> Stored<'_, Vec<UsageHour>> {
        Box::pin(async move {
            let sql = "select owner, metric, hour, least(amount, 9223372036854775807)::bigint as amount, changed
                       from flow_usage_hours where changed > $1 order by changed limit $2";
            let rows = sqlx::query(sql).bind(changed).bind(limit).fetch_all(&self.0).await?;
            let hour = |row: &PgRow| {
                Ok(UsageHour {
                    owner: row.try_get("owner")?,
                    metric: row.try_get("metric")?,
                    hour: row.try_get("hour")?,
                    amount: row.try_get("amount")?,
                    changed: row.try_get("changed")?,
                })
            };
            Ok(rows.iter().map(hour).collect::<Result<_, sqlx::Error>>()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Passes on what comes to it for the database, until it is told that those there now are dead.
    async fn line_to(database: String, dead: tokio::sync::watch::Receiver<u32>) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut here, _)) = listener.accept().await {
                let (database, mut dead) = (database.clone(), dead.clone());
                dead.mark_unchanged();
                tokio::spawn(async move {
                    let mut there = tokio::net::TcpStream::connect(database).await.unwrap();
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut here, &mut there) => {}
                        // Nobody is told: what is sent is not answered.
                        _ = dead.changed() => std::future::pending().await,
                    }
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn a_connection_that_died_in_its_sleep_does_not_hold_up_a_request() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return };
        let to: PgConnectOptions = url.parse().unwrap();
        let (kill, dead) = tokio::sync::watch::channel(0);
        let port = line_to(format!("{}:{}", to.get_host(), to.get_port()), dead).await;
        let store = Postgres::open(to.host("127.0.0.1").port(port), 1).await.unwrap();
        // It is asked once more as it goes back to the pool.
        while store.0.num_idle() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        kill.send(1).unwrap();
        let read = tokio::time::timeout(Duration::from_secs(5), store.due(0, 1)).await;
        assert!(read.expect("it is noticed soon").is_ok());
    }

    #[tokio::test]
    async fn on_supabase_whoever_has_the_public_key_reads_nothing() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return };
        let mut admin = PgConnection::connect(&url).await.unwrap();
        // Another test run may have made it.
        let _ = raw_sql("create role anon").execute(&mut admin).await;
        let store = Postgres::connect_apart(&url).await.unwrap();
        let note = Doc { version: 1, body: Some(json!({"title": "mine"})), ..Doc::default() };
        let batch = Batch { put: vec![(Key::new("note", "1"), note)], ..Batch::default() };
        assert!(store.commit(batch).await.unwrap());

        let count = "select count(*) from flow_docs";
        let mut theirs = store.0.begin().await.unwrap();
        let schema: String = sqlx::query_scalar("select current_schema()").fetch_one(&mut *theirs).await.unwrap();
        let open =
            format!("grant usage on schema {schema} to anon; grant all on flow_docs to anon; set local role anon");
        raw_sql(AssertSqlSafe(open)).execute(&mut *theirs).await.unwrap();
        assert_eq!(sqlx::query_scalar::<_, i64>(count).fetch_one(&mut *theirs).await.unwrap(), 0);
        theirs.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn servers_that_add_up_at_once_count_each_record_once() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return };
        let store = Postgres::connect_apart(&url).await.unwrap();
        for part in 0..4 {
            let some =
                (0..500).map(|nth| Usage::new("acme", "tokens", 1, &format!("{part}-{nth}")).at(nth * HOUR_MS / 100));
            store.record(some.collect()).await.unwrap();
        }
        let adding = async || {
            for _ in 0..40 {
                store.add_up(5, 100).await.unwrap();
            }
        };
        tokio::join!(adding(), adding(), adding());
        let hours = store.hours(0, 100).await.unwrap();
        assert_eq!((hours.len(), hours.iter().map(|hour| hour.amount).sum::<i64>()), (5, 2_000));
        assert!(hours.windows(2).all(|two| two[0].changed < two[1].changed));
        assert_eq!(store.used("acme", "tokens", 3 * HOUR_MS).await.unwrap(), 800);
        // None is left to be added.
        assert_eq!(store.add_up(5, 100).await.unwrap(), 0);
    }
}
