use std::{str::FromStr, sync::Arc, time::{SystemTime, UNIX_EPOCH}};

use argon2::{
    Argon2, PasswordHash, PasswordHasher, PasswordVerifier,
    password_hash::{SaltString, rand_core},
};
// use itertools::Itertools;
use serde::Serialize;
use sqlx::{
    QueryBuilder, Sqlite, query, query_scalar, sqlite::{self, SqlitePool},
};
use tokio::sync::Notify;

const SQLITE_BIND_LIMIT: usize = 100;

#[derive(Serialize, Debug)]
pub(crate) struct Game {
    pub id: i64,
    pub name: String,
    pub description: String,
}

impl Game {
    fn new(id: i64, name: String, description: String) -> Self {
        Self {
            id,
            name,
            description,
        }
    }
}

#[derive(Serialize, Debug)]
pub(crate) struct Event {
    pub id: i64,
    pub game_id: i64,
    pub created: i64,
    pub name: String,
    pub description: String,
}

impl Event {
    fn new(id: i64, game_id: i64, created: i64, name: String, description: String) -> Self {
        Self {
            id,
            game_id,
            created,
            name,
            description,
        }
    }
}

#[derive(Serialize, Debug)]
pub(crate) struct Bot {
    pub id: i64,
    pub bot_hash: Vec<u8>,
    pub created: i64,
    pub user_id: i64,
    pub game_id: i64,
}

impl Bot {
    fn new(id: i64, bot_hash: Vec<u8>, created: i64, user_id: i64, game_id: i64) -> Self {
        Self {
            id,
            bot_hash,
            created,
            user_id,
            game_id,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BotHash {
    pub id: i64,
    pub bot_hash: Vec<u8>,
}

impl BotHash {
    fn new(id: i64, bot_hash: Vec<u8>) -> Self {
        Self {
            id,
            bot_hash,
        }
    }
}

#[derive(Debug)]
pub(crate) struct EventEnd {
    pub id: i64,
    pub time: i64,
}

/// gets the time since the unix epoch
fn database_time() -> i64 {
    let time = match SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) {
        Ok(time) => time,
        Err(_) => return -1,
    };
    let time = time.as_secs() as i64;
    time
}

pub(crate) async fn initialize() -> anyhow::Result<SqlitePool> {
    let options = sqlite::SqliteConnectOptions::from_str(&std::env::var("DATABASE_URL")?)?
        .foreign_keys(true)
        .create_if_missing(false)
        .busy_timeout(std::time::Duration::from_secs(5));

    let pool = SqlitePool::connect_with(options)
        .await
        .map_err(anyhow::Error::from)?;

    query("PRAGMA journal_mode = WAL;")
        .execute(&pool)
        .await
        .map_err(anyhow::Error::from)?;

    Ok(pool)
}

pub(crate) async fn create_user(
    pool: &SqlitePool,
    username: String,
    passwd: String,
) -> anyhow::Result<i64> {
    let salt = SaltString::generate(&mut rand_core::OsRng);
    let argon2 = Argon2::default();
    let password_hash = argon2
        .hash_password(passwd.as_bytes(), &salt)
        .map_err(|_| anyhow::Error::msg("argon2 hashing failed"))?;

    let mut transaction = pool.begin().await?;

    let time = database_time();

    let id = query!(
        "insert into user (username, created) values ( ?1, ?2 )",
        username,
        time
    )
    .execute(&mut *transaction)
    .await?
    .last_insert_rowid();

    let salt_string = salt.as_str();
    let hash_string = password_hash.to_string();

    query!(
        "insert into passwd ( user_id, algo, salt, pass_hash) values ( ?1, ?2, ?3, ?4 )",
        id,
        0,
        salt_string,
        hash_string
    )
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;

    Ok(id)
}

pub(crate) async fn login_user(
    pool: &SqlitePool,
    username: String,
    passwd: String,
) -> anyhow::Result<i64> {
    let mut conn = pool.acquire().await?;

    let rec = query!(
        "select passwd.user_id, passwd.algo, passwd.options, passwd.salt, passwd.pass_hash
        from user inner join passwd on user.id = passwd.user_id
        where user.username = ?1",
        username
    )
    .fetch_one(&mut *conn)
    .await?;

    let hash_str = String::from_utf8_lossy(&rec.pass_hash);

    let parsed_hash = PasswordHash::new(&hash_str)
        .map_err(|_| anyhow::Error::msg("passwd hash failed to parse"))?;
    Argon2::default()
        .verify_password(passwd.as_bytes(), &parsed_hash)
        .map_err(|_| anyhow::Error::msg("passwd failed to verify"))?;

    Ok(rec.user_id)
}

pub(crate) async fn get_games(pool: &SqlitePool) -> anyhow::Result<Vec<Game>> {
    let mut conn = pool.acquire().await?;

    let games: Vec<Game> = query!("select * from game")
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|rec| Game::new(rec.id, rec.game_name, rec.game_description))
        .collect();

    Ok(games)
}

pub(crate) async fn user_exists(pool: &SqlitePool, id: i64) -> anyhow::Result<bool> {
    let mut conn = pool.acquire().await?;

    let user_exists: _ = query_scalar!(
        "select exists(select 1 from user where id = ?1) as \"exists!: bool\"",
        id
    )
    .fetch_one(&mut *conn)
    .await
    .unwrap_or(false);

    Ok(user_exists)
}

pub(crate) async fn get_username(pool: &SqlitePool, id: i64) -> anyhow::Result<String> {
    let mut conn = pool.acquire().await?;

    let username = query!("select username from user where id = ?1", id)
        .fetch_one(&mut *conn)
        .await?;

    Ok(username.username)
}

pub(crate) async fn make_user_admin(pool: &SqlitePool, id: i64) -> anyhow::Result<()> {
    let mut conn = pool.acquire().await?;

    query!("insert into administrator (user_id) values ( ?1 )", id)
        .execute(&mut *conn)
        .await?;

    Ok(())
}

pub(crate) async fn user_is_admin(pool: &SqlitePool, id: i64) -> anyhow::Result<bool> {
    let mut conn = pool.acquire().await?;

    let is_admin = query!("select * from administrator where user_id = ?1", id)
        .fetch_one(&mut *conn)
        .await
        .map(|req| req.user_id == id)
        .unwrap_or(false);

    Ok(is_admin)
}

pub(crate) async fn get_game_with_name(
    pool: &SqlitePool,
    name: &str,
) -> anyhow::Result<(i64, String)> {
    let mut conn = pool.acquire().await?;

    let res = query!("select * from game where game_name = ?1", name)
        .fetch_one(&mut *conn)
        .await?;

    Ok((res.id, res.game_description))
}

pub(crate) async fn get_event_with_name(pool: &SqlitePool, name: &str) -> anyhow::Result<Event> {
    let mut conn = pool.acquire().await?;

    let res = query!("select * from game_event where event_name = ?1", name)
        .fetch_optional(&mut *conn)
        .await?
        .unwrap();

    Ok(Event::new(
        res.id,
        res.game_id,
        res.created,
        res.event_name,
        res.event_description,
    ))
}

pub(crate) async fn get_event_with_id(pool: &SqlitePool, id: i64) -> anyhow::Result<Event> {
    let mut conn = pool.acquire().await?;

    let res = query!("select * from game_event where id = ?1", id)
        .fetch_optional(&mut *conn)
        .await?
        .unwrap();

    Ok(Event::new(
        res.id,
        res.game_id,
        res.created,
        res.event_name,
        res.event_description,
    ))
}

pub(crate) async fn get_all_event_names(pool: &SqlitePool) -> anyhow::Result<Vec<String>> {
    let mut conn = pool.acquire().await?;

    let res = query!("select event_name from game_event")
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|e| e.event_name)
        .collect();

    Ok(res)
}

pub(crate) async fn get_game_event_names(
    pool: &SqlitePool,
    game: &str,
) -> anyhow::Result<Vec<String>> {
    let mut conn = pool.acquire().await?;

    let res = query!(
        "select event_name
        from game_event inner join game on game_event.game_id = game.id
        where game.game_name = ?1",
        game
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|e| e.event_name)
    .collect();

    Ok(res)
}

pub(crate) async fn create_end_code(pool: &SqlitePool, name: &str) -> anyhow::Result<i64> {
    let mut conn = pool.acquire().await?;

    let id = query!("insert into game_code (code) values ( ?1 )", name)
        .execute(&mut *conn)
        .await?
        .last_insert_rowid();

    Ok(id)
}

// todo: missing collum (closes)
pub(crate) async fn create_event(
    pool: &SqlitePool,
    notify: &Arc<Notify>,
    name: &str,
    for_game: i64,
    description: &str,
    closes: &Option<SystemTime>,
) -> anyhow::Result<i64> {
    let name = name.trim();

    if name.is_empty() {
        return Err(anyhow::Error::msg("event name is empty"));
    }

    let closes = closes.map(|t| t.duration_since(UNIX_EPOCH).map(|t| t.as_secs() as i64).unwrap_or(-1));

    let mut conn = pool.acquire().await?;

    let time = database_time();

    let id = query!(
        "insert into game_event (game_id, event_name, created, event_description, closes)
        values ( ?1, ?2, ?3, ?4, ?5 )",
        for_game,
        name,
        time,
        description,
        closes
    )
    .execute(&mut *conn)
    .await?
    .last_insert_rowid();

    notify.notify_waiters();

    Ok(id)
}

pub(crate) async fn get_next_event(
    pool: &SqlitePool,
) -> anyhow::Result<EventEnd> {
    let mut conn = pool.acquire().await?;

    let time = query!(
        "select id, closes from game_event where closed is null and closes is not null order by closes asc limit 1"
    )
    .fetch_optional(&mut *conn)
    .await?;

    time
        .and_then(|rec|
            match rec.closes {
                Some(time) => Some(EventEnd { id: rec.id, time }),
                None => None,
            }
        )
        .ok_or(anyhow::Error::msg("no next event found"))
}

pub(crate) async fn close_event_to_submissions(
    pool: &SqlitePool,
    event_id: i64
) -> anyhow::Result<()> {
    let mut conn = pool.acquire().await?;

    let time = database_time();

    // might need or fail/abort/etc. insted of or rollback
    let result = query!(
        "update or abort game_event set closed = ?1
        where id = ?2 and closes is not null",
        time,
        event_id,
    )
    .execute(&mut *conn)
    .await?;

    if result.rows_affected() == 0 {
        return Err(anyhow::Error::msg("no rows updated"));
    }

    Ok(())
}

pub(crate) async fn get_bots_for_event(
    pool: &SqlitePool,
    event_id: i64,
) -> anyhow::Result<Vec<BotHash>> {
    let mut conn = pool.acquire().await?;

    let result = query!(
        "select bpe.bot_id, usb.bot_hash
        from bot_participates_in_event as bpe
        inner join user_submitted_bot usb on bpe.bot_id = usb.id
        where bpe.event_id = ?1",
        event_id
    )
    .fetch_all(&mut *conn)
    .await?;

    let hashes = result.into_iter()
        .map(|e| {
            BotHash::new(e.bot_id, e.bot_hash)
        })
        .collect();

    Ok(hashes)
}

pub(crate) async fn write_turn_results(
    pool: &SqlitePool,
    event_id: i64,
    turn_points: &std::collections::HashMap<i64, (i64, i64)>,
) -> anyhow::Result<()> {
    let mut transaction = pool.begin().await?;

    // bulk insert must use: https://docs.rs/sqlx/latest/sqlx/struct.QueryBuilder.html
    // postgres should use `UNNEST` instead
    if turn_points.is_empty() {
        return Ok(());
    }

    let turn_points: Vec<_> = turn_points.iter()
        .collect();

    for scores in turn_points.chunks(SQLITE_BIND_LIMIT / 3).into_iter() {
        let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(
            "insert or abort into event_results (event_id, bot_id, result_number) "
        );


        qb.push_values(scores, |mut b, (bot_id, (score, replicas))| {
            b.push_bind(event_id)
                .push_bind(*bot_id)
                .push_bind(score / replicas);
        });

        let query = qb.build();

        query.execute(&mut *transaction).await?;
    };

    let time = database_time();

    let result = query!(
        "update or abort game_event set completed = ?1
        where id = ?2 and completed is null and closed is not null",
        time,
        event_id,
    )
    .execute(&mut *transaction)
    .await?;

    if result.rows_affected() == 0 {
        return Err(anyhow::Error::msg("no rows updated"));
    }


    transaction.commit().await?;
    Ok(())
}

pub(crate) async fn create_game(
    pool: &SqlitePool,
    name: &str,
    description: &str,
) -> anyhow::Result<i64> {
    let mut conn = pool.acquire().await?;

    let id = query!(
        "insert into game (game_name, game_description) values ( ?1, ?2 )",
        name,
        description
    )
    .execute(&mut *conn)
    .await?
    .last_insert_rowid();

    Ok(id)
}

pub(crate) async fn create_user_submitted_bot_for_event(
    pool: &SqlitePool,
    hash: &[u8],
    created: i64,
    user_id: i64,
    event_name: &str,
) -> anyhow::Result<i64> {
    let mut transaction = pool.begin().await?;

    let bot_id: i64 = query!(
        "insert into user_submitted_bot ( bot_hash, created, user_id, game_id )
        values ( ?1, ?2, ?3, ( select game_id from game_event where event_name = ?4 ) )
        on conflict(user_id, bot_hash) do update set user_id = excluded.user_id
        returning id",
        hash,
        created,
        user_id,
        event_name,
    )
    .fetch_one(&mut *transaction)
    .await?
    .id
    .ok_or(anyhow::Error::msg("missing return id (user_submitted_bot)"))?;

    query!(
        "insert into bot_participates_in_event ( bot_id, event_id )
        values ( ?1, ( select id from game_event where event_name = ?2 ) )",
        bot_id,
        event_name
    )
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;

    Ok(bot_id)
}

pub(crate) async fn create_user_submitted_bot(
    pool: &SqlitePool,
    hash: &[u8],
    created: i64,
    user_id: i64,
    game_id: i64,
) -> anyhow::Result<i64> {
    let mut conn = pool.acquire().await?;
    let bot_id: i64 = query!(
        "insert into user_submitted_bot ( bot_hash, created, user_id, game_id )
        values ( ?1, ?2, ?3, ?4 )
        on conflict(user_id, bot_hash) do update set user_id = excluded.user_id
        returning id",
        hash,
        created,
        user_id,
        game_id,
    )
    .fetch_one(&mut *conn)
    .await?
    .id
    .ok_or(anyhow::Error::msg("missing return id (user_submitted_bot)"))?;

    Ok(bot_id)
}

pub(crate) async fn get_bots_from_user(pool: &SqlitePool, id: i64) -> anyhow::Result<Vec<Bot>> {
    let mut conn = pool.acquire().await?;

    let bot_hashes = query!("select * from user_submitted_bot where user_id = ?1", id)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|rec| {
            Bot::new(
                rec.id,
                rec.bot_hash,
                rec.created,
                rec.user_id,
                rec.game_id,
            )
        })
        .collect();

    Ok(bot_hashes)
}

pub(crate) async fn get_bots_from_event_and_user(
    pool: &SqlitePool,
    event_id: i64,
    user_id: i64,
) -> anyhow::Result<Vec<i64>> {
    let mut conn = pool.acquire().await?;

    let bot_hashes = query!(
        "select bot_id
        from user_submitted_bot inner join bot_participates_in_event
        on user_submitted_bot.id = bot_participates_in_event.bot_id
        where user_id = ?1 and bot_participates_in_event.event_id = ?2",
        user_id,
        event_id
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|rec| rec.bot_id)
    .collect();

    Ok(bot_hashes)
}
