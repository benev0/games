mod database;

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Router, body::Bytes, extract::{DefaultBodyLimit, FromRef, Multipart, Path, Request, State}, http::StatusCode, middleware::{self, Next}, response::{Html, IntoResponse, Redirect, Response}, routing::{get, post},
};
use axum_extra::extract::{
    CookieJar, Form, PrivateCookieJar,
    cookie::{Cookie, Key},
};
use axum_htmx::HxBoosted;
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use chrono::NaiveDateTime;
use minijinja::{Environment, path_loader};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use sha3::{Digest, Sha3_512};
use sqlx::{Pool, Sqlite, SqlitePool};
use tokio::{
    io::AsyncWriteExt,
    net::TcpListener,
    sync::{Notify, Semaphore},
    task::JoinSet,
};

use minijinja::context;
use tower::ServiceBuilder;
use tower_http::{catch_panic::CatchPanicLayer, trace::TraceLayer, services::ServeDir};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::database::{
    close_event_to_submissions, create_end_code, create_event, create_game, create_user,
    create_user_submitted_bot, create_user_submitted_bot_for_event, get_all_event_names,
    get_bots_for_event, get_bots_from_event_and_user, get_bots_from_user, get_event_with_id,
    get_event_with_name, get_game_event_names, get_game_with_name, get_games, get_next_event,
    get_username, login_user, make_user_admin, user_exists, user_is_admin, write_turn_results,
};

const MAX_SIMULTANEOUS_TOURNAMENT_GAMES: usize = 10;
const MAX_BODY_SIZE: usize = 512 * 1024;

static ENV: Lazy<Environment<'static>> = Lazy::new(|| {
    let mut env = Environment::new();
    env.set_loader(path_loader("templates"));
    env
});

// todo: this needs to be data in the future
enum GameIDS {
    Gravitrips = 1,
    Chess = 2,
}

enum SiteError {
    MultipartFail,
    MissingField
}

impl IntoResponse for SiteError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            SiteError::MultipartFail => (StatusCode::FORBIDDEN, "request body too long"),
            SiteError::MissingField => (StatusCode::BAD_REQUEST, "missing or misformatted field"),
        };
        (status, message).into_response()
    }
}

impl TryFrom<u64> for GameIDS {
    type Error = anyhow::Error;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(GameIDS::Gravitrips),
            2 => Ok(GameIDS::Chess),
            _ => Err(anyhow::Error::msg("game does not exist")),
        }
    }
}

impl TryFrom<i64> for GameIDS {
    type Error = anyhow::Error;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        (value as u64).try_into()
    }
}

#[derive(Clone)]
struct SiteState {
    key: Key,
    database: Pool<Sqlite>,
    turn_work_notification: Arc<Notify>,
}

impl FromRef<SiteState> for Key {
    fn from_ref(state: &SiteState) -> Self {
        state.key.clone()
    }
}

#[derive(Deserialize, Debug)]
struct Login {
    uname: String,
    passwd: String,
}

#[derive(Deserialize, Debug)]
struct Signup {
    uname: String,
    passwd: String,
    confirm_passwd: String,
}

// forum data
#[derive(Deserialize, Debug)]
struct GameInfo {
    name: String,
    description: String,
}

// forum data
#[derive(Deserialize, Debug)]
struct EventInfo {
    name: String,
    game: i64,
    closes: String,
    description: String,
}

// forum data
#[derive(Deserialize, Debug)]
struct EndCodeInfo {
    name: String,
}

// forum data
#[derive(Deserialize, Debug)]
struct DualData {
    game: u64,
    bot1: String,
    bot2: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();

    let pool = database::initialize().await?;

    let notify = Arc::new(Notify::new());

    let turn_notify = notify.clone();
    let turn_pool = pool.clone();
    let _turn_runner = tokio::spawn(async move {
        loop {
            let (wake_time, event_id) = match get_next_event(&turn_pool).await {
                Ok(next_turn) => (
                    UNIX_EPOCH + Duration::from_secs(next_turn.time as u64),
                    next_turn.id,
                ),
                Err(_) => {
                    turn_notify.notified().await;
                    continue;
                }
            };

            let now = Instant::now();
            let wake_instant = match wake_time.duration_since(SystemTime::now()) {
                Ok(durration) => now + durration,
                Err(_) => now,
            }
            .into();

            tokio::select! {
                //
                _ = tokio::time::sleep_until(wake_instant) => {
                    // log failure here
                    let _ = run_tournament(&turn_pool, event_id).await;
                }

                // new event is ready: do nothing go back and compute what the next event is
                _ = turn_notify.notified() => {}
            };
        }
    });

    let state = SiteState {
        key: Key::generate(),
        database: pool,
        turn_work_notification: notify,
    };

    let public_routes = Router::new()
        .route("/login", get(login))
        .route("/login", post(login_submit))
        .route("/signup", get(signup))
        .route("/signup", post(signup_submit))
        .route("/logout", post(logout))
        // todo: add middleware to purge bad cookies and redirect away when logged in
        .with_state(state.clone());

    let protected_routes = Router::new()
        .route("/", get(games))
        .route("/profile", get(profile))
        .route("/submit-bot", get(Redirect::to("/profile")))
        .route("/submit-bot", post(submit_bot))
        .route("/settings", get(settings))
        .route("/games/{game}", get(specific_game))
        .route("/dual", get(Redirect::to("/profile")))
        .route("/dual", post(dual))
        .route("/events", get(events))
        .route("/event/{event_name}", get(event))
        .route("/event/{event_name}", post(submit_new_bot_for_event))
        .route("/adminme", get(admin))
        .route("/adminme", post(make_admin))
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(state.clone(), require_auth));

    let admin_routes = Router::new()
        .route("/game", get(admin_game))
        .route("/game", post(admin_make_game))
        .route("/event", get(admin_event))
        .route("/event", post(admin_make_event))
        .route("/end-code", get(admin_end_code))
        .route("/end-code", post(admin_make_end_code))
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(state, require_admin));

    let app = Router::new()
        .nest("/admin", admin_routes)
        .merge(protected_routes)
        .merge(public_routes)
        .nest_service("/static",
            ServiceBuilder::new()
                .service(ServeDir::new("static"))
        )
        // todo: protect csrf better
        // use in order of preference low to high: origin headers, double cookie submit, or http3
        .layer(DefaultBodyLimit::max(MAX_BODY_SIZE))
        .layer(CatchPanicLayer::new())
        .layer(TraceLayer::new_for_http());

    let listener = TcpListener::bind("0.0.0.0:3000").await?;

    println!("listening on {}", listener.local_addr()?);
    axum::serve(listener, app).await?;

    Ok(())
}

fn init_tracing() {
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new("info,tower_http=trace"))
        .with(tracing_subscriber::fmt::layer())
        .init();
}

fn get_user_id(jar: PrivateCookieJar) -> anyhow::Result<i64> {
    let auth = jar
        .get("auth")
        .ok_or(anyhow::Error::msg("failed to retrieve valid cookie"))?;

    auth.value().parse().map_err(anyhow::Error::from)
}

async fn require_admin(
    State(state): State<SiteState>,
    jar: CookieJar,
    request: Request,
    next: Next,
) -> Response {
    let auth = if let Some(auth) = jar
        .get("auth")
        .and_then(|cookie| PrivateCookieJar::new(state.key).decrypt(cookie.clone()))
    {
        auth
    } else {
        return Redirect::to("/login").into_response();
    };

    if let Ok(auth) = auth.value().parse()
        && let Ok(true) = user_is_admin(&state.database, auth).await
    {
        next.run(request).await
    } else {
        StatusCode::BAD_REQUEST.into_response()
    }
}

async fn require_auth(
    State(state): State<SiteState>,
    jar: CookieJar,
    request: Request,
    next: Next,
) -> Response {
    let auth = if let Some(auth) = jar
        .get("auth")
        .and_then(|cookie| PrivateCookieJar::new(state.key).decrypt(cookie.clone()))
    {
        auth
    } else {
        return Redirect::to("/login").into_response();
    };

    if let Ok(auth) = auth.value().parse()
        && let Ok(true) = user_exists(&state.database, auth).await
    {
        next.run(request).await
    } else {
        Redirect::to("/login").into_response()
    }
}

async fn login_submit(
    State(state): State<SiteState>,
    HxBoosted(hx_boosted): HxBoosted,
    jar: PrivateCookieJar,
    Form(login_data): Form<Login>,
) -> (PrivateCookieJar, Response) {
    // give cookie and redirect to "/"" on success (htmx and standard flavors)
    // stay on login on failure (htmx and standard flavors)

    match login_user(&state.database, login_data.uname, login_data.passwd).await {
        Ok(uid) => {
            let updated_jar = jar.add(
                Cookie::build(("auth", uid.to_string()))
                    .http_only(true)
                    .same_site(axum_extra::extract::cookie::SameSite::Strict)
                    .secure(true)
                    .build(),
            );

            (updated_jar, Redirect::to("/").into_response())
        }
        Err(_) => (
            jar,
            decide_htmx(hx_boosted, "login", context! {}).into_response(),
        ),
    }
}

async fn signup_submit(
    State(state): State<SiteState>,
    HxBoosted(hx_boosted): HxBoosted,
    jar: PrivateCookieJar,
    Form(signup_data): Form<Signup>,
) -> (PrivateCookieJar, Response) {
    // give cookie and redirect to "/" on success (htmx and standard flavors)
    // stay on login on failure (htmx and standard flavors)
    if signup_data.passwd != signup_data.confirm_passwd {
        return (
            jar,
            decide_htmx(hx_boosted, "signup", context! {}).into_response(),
        );
    }

    match create_user(&state.database, signup_data.uname, signup_data.passwd).await {
        Ok(uid) => {
            let updated_jar = jar.add(
                Cookie::build(("auth", uid.to_string()))
                    .http_only(true)
                    .same_site(axum_extra::extract::cookie::SameSite::Strict)
                    .secure(true)
                    .build(),
            );

            (updated_jar, Redirect::to("/").into_response())
        }
        Err(_) => (
            jar,
            decide_htmx(hx_boosted, "signup", context! {}).into_response(),
        ),
    }
}

async fn logout(jar: CookieJar) -> (CookieJar, Response) {
    let new_jar = jar.remove(Cookie::from("auth"));
    let resp = Redirect::to("/login").into_response();
    (new_jar, resp)
}

async fn login(HxBoosted(hx_boosted): HxBoosted) -> Html<String> {
    decide_htmx(hx_boosted, "login", context! {})
}

async fn signup(HxBoosted(hx_boosted): HxBoosted) -> Html<String> {
    decide_htmx(hx_boosted, "signup", context! {})
}

async fn games(State(state): State<SiteState>, HxBoosted(hx_boosted): HxBoosted) -> Html<String> {
    let game_list = get_games(&state.database).await.unwrap();
    decide_htmx(hx_boosted, "games", context! { games => game_list })
}

async fn profile(
    State(state): State<SiteState>,
    HxBoosted(hx_boosted): HxBoosted,
    jar: PrivateCookieJar,
) -> Html<String> {
    let id = get_user_id(jar).unwrap();
    let username = get_username(&state.database, id)
        .await
        .unwrap_or("Unknown Username".to_owned());
    let bot_hashes: Vec<String> = get_bots_from_user(&state.database, id)
        .await
        .unwrap_or(Vec::new())
        .iter()
        .map(|bot| URL_SAFE.encode(&bot.bot_hash))
        .collect();

    #[derive(Serialize)]
    struct Game<'a> {
        name: &'a str,
        id: u64,
    }
    let games = vec![Game {
        name: "gravitrips",
        id: 1,
    }, Game {
        name: "chess",
        id: 1,
    }];

    decide_htmx(
        hx_boosted,
        "profile",
        context! { username => username, bot_submissions => bot_hashes, games => games },
    )
}

async fn submit_bot(
    State(state): State<SiteState>,
    HxBoosted(_hx_boosted): HxBoosted,
    jar: PrivateCookieJar,
    mut multipart: Multipart,
) -> Result<Html<String>, SiteError> {
    let user_id = get_user_id(jar).unwrap();

    let mut data: Option<Bytes> = None;
    let mut game_id: Option<i64> = None;

    while let Some(field) = multipart.next_field().await.map_err(|_| SiteError::MultipartFail)? {
        match field.name() {
            Some("bot") => {
                data = field.bytes().await.ok();
            }
            Some("game-selector") => {
                let v = field.text().await.ok();
                game_id = v.and_then(|s| s.parse().ok());
            }
            Some(_) => {}
            None => {}
        };
    }

    let data = match data {
        Some(data) => data,
        None => return Err(SiteError::MissingField),
    };

    let game_id = match game_id {
        Some(game_id) => game_id,
        None => return Err(SiteError::MissingField),
    };

    let hash = save_file(&data).await.unwrap();

    let _ = create_user_submitted_bot(&state.database, &hash, 0, user_id, game_id)
        .await
        .unwrap();
    return Ok(Html("success".to_string()));
}

async fn save_file(data: &Bytes) -> Result<[u8; 64], anyhow::Error> {
    let mut hasher = Sha3_512::new();
    hasher.update(&data);
    let hash = hasher.finalize();
    let filename = URL_SAFE.encode(hash);

    match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(format!("./bots/{}.wasm", filename))
        .await
    {
        Ok(mut file) => {
            let _ = file.write(&data).await;
        }
        Err(_) => {}
    };
    let hash = core::array::from_fn(|i| hash[i]);
    Ok(hash)
}

async fn settings(HxBoosted(hx_boosted): HxBoosted) -> Html<String> {
    decide_htmx(hx_boosted, "settings", context! {})
}

async fn specific_game(
    State(state): State<SiteState>,
    Path(game_name): Path<String>,
    HxBoosted(hx_boosted): HxBoosted,
) -> Html<String> {
    let (_id, description) = get_game_with_name(&state.database, &game_name)
        .await
        .unwrap_or((0, "game not found".to_string()));
    let event_names = get_game_event_names(&state.database, &game_name)
        .await
        .unwrap();
    decide_htmx(
        hx_boosted,
        "games_",
        context! { game => game_name, description => description, events => event_names},
    )
}

async fn dual(
    // State(state): State<SiteState>,
    HxBoosted(hx_boosted): HxBoosted,
    Form(dual): Form<DualData>,
) -> Html<String> {
    let winner = run_game(dual.game.try_into().unwrap(), &[&dual.bot1, &dual.bot2])
        .await
        .unwrap_or(0);
    decide_htmx_multi(
        hx_boosted,
        "dual_result",
        "profile",
        context! { winner => winner },
    )
}

async fn events(State(state): State<SiteState>, HxBoosted(hx_boosted): HxBoosted) -> Html<String> {
    let event_names = get_all_event_names(&state.database).await.unwrap();
    decide_htmx(hx_boosted, "events", context! { events => event_names })
}

async fn event(
    State(state): State<SiteState>,
    Path(event_name): Path<String>,
    HxBoosted(hx_boosted): HxBoosted,
    jar: PrivateCookieJar,
) -> Html<String> {
    let user_id = get_user_id(jar).unwrap(); // should be a 400 range error on fail
    let event_data = get_event_with_name(&state.database, &event_name)
        .await
        .unwrap();
    let submissions = get_bots_from_event_and_user(&state.database, event_data.id, user_id)
        .await
        .unwrap();
    let available_bots = get_bots_from_user(&state.database, user_id).await.unwrap();
    decide_htmx(
        hx_boosted,
        "event_",
        context! { event => event_data, submissions => submissions, available_bots => available_bots },
    )
}

async fn submit_new_bot_for_event(
    State(state): State<SiteState>,
    Path(event_name): Path<String>,
    HxBoosted(_hx_boosted): HxBoosted,
    jar: PrivateCookieJar,
    mut multipart: Multipart,
) -> Html<String> {
    let user_id = get_user_id(jar).unwrap();

    let mut data: Option<Bytes> = None;

    while let Some(field) = multipart.next_field().await.unwrap() {
        match field.name() {
            Some("bot") => {
                data = field.bytes().await.ok();
            }
            Some(_) => {}
            None => {}
        };
    }

    let data = match data {
        Some(data) => data,
        None => return Html("failure".to_string()),
    };

    let hash = save_file(&data).await.unwrap();

    let _ = create_user_submitted_bot_for_event(&state.database, &hash, 0, user_id, &event_name)
        .await
        .unwrap();
    Html("success".to_string())
}

async fn admin_game(HxBoosted(hx_boosted): HxBoosted) -> Html<String> {
    decide_htmx(hx_boosted, "admin/game", context! {})
}

async fn admin_make_game(State(state): State<SiteState>, Form(game): Form<GameInfo>) -> StatusCode {
    match create_game(&state.database, &game.name, &game.description).await {
        Ok(_) => StatusCode::CREATED,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn admin_event(
    State(state): State<SiteState>,
    HxBoosted(hx_boosted): HxBoosted,
) -> Html<String> {
    let games = get_games(&state.database).await.unwrap();
    decide_htmx(hx_boosted, "admin/event", context! { games => games })
}

async fn admin_make_event(
    State(state): State<SiteState>,
    Form(event): Form<EventInfo>,
) -> StatusCode {
    let closes = parse_datetime_local_string_as_utc(&event.closes).ok();
    match create_event(
        &state.database,
        &state.turn_work_notification,
        &event.name,
        event.game,
        &event.description,
        &closes,
    )
    .await
    {
        Ok(_) => StatusCode::CREATED,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn admin_end_code(HxBoosted(hx_boosted): HxBoosted) -> Html<String> {
    decide_htmx(hx_boosted, "admin/end_code", context! {})
}

async fn admin_make_end_code(
    State(state): State<SiteState>,
    Form(end_code): Form<EndCodeInfo>,
) -> StatusCode {
    match create_end_code(&state.database, &end_code.name).await {
        Ok(_) => StatusCode::CREATED,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn admin(
    State(state): State<SiteState>,
    HxBoosted(hx_boosted): HxBoosted,
    jar: PrivateCookieJar,
) -> Html<String> {
    let id = get_user_id(jar).unwrap();
    let user_is_admin = user_is_admin(&state.database, id).await.unwrap_or(false);

    decide_htmx(hx_boosted, "admin", context! {is_admin => user_is_admin})
}

async fn make_admin(
    State(state): State<SiteState>,
    HxBoosted(hx_boosted): HxBoosted,
    jar: PrivateCookieJar,
) -> Html<String> {
    let id = get_user_id(jar).unwrap();

    let success = if cfg!(feature = "admin-bootstrap") {
        make_user_admin(&state.database, id).await.is_ok()
    } else {
        false
    };

    decide_htmx(hx_boosted, "admin", context! {is_admin => success})
}

fn decide_htmx<S>(htmx: bool, template: &str, ctx: S) -> Html<String>
where
    S: Serialize,
{
    let template = match htmx {
        true => ENV.get_template(&format!("partials/{}.html", template)),
        false => ENV.get_template(&format!("pages/{}.html", template)),
    };

    // todo: or 500 (switch to status result<html, status code>)
    let template = template.unwrap();
    Html(template.render(ctx).unwrap())
}

fn decide_htmx_multi<S>(htmx: bool, template: &str, template_degraded: &str, ctx: S) -> Html<String>
where
    S: Serialize,
{
    let template = match htmx {
        true => ENV.get_template(&format!("partials/{}.html", template)),
        false => ENV.get_template(&format!("pages/{}.html", template_degraded)),
    };

    // todo: or 500 (switch to status result<html, status code>)
    let template = template.unwrap();
    Html(template.render(ctx).unwrap())
}

async fn run_game(game: GameIDS, bots: &[&str]) -> anyhow::Result<u64> {
    match game {
        GameIDS::Gravitrips => gravitrips::main(
            &format!("bots/{}.wasm", bots[0]),
            &format!("bots/{}.wasm", bots[1]),
            Some(100_000),
        ),
        GameIDS::Chess => Err(anyhow::Error::msg("chess not implemented")),
    }
}

// currenty hardcoded for dualing
async fn run_tournament(database: &SqlitePool, event_id: i64) -> anyhow::Result<()> {
    close_event_to_submissions(database, event_id).await?;

    let bot_data = get_bots_for_event(database, event_id).await?;
    let game_id = get_event_with_id(database, event_id).await?;

    let mut set = JoinSet::new();
    let semaphore = Arc::new(Semaphore::new(MAX_SIMULTANEOUS_TOURNAMENT_GAMES));

    // should gate round robbin by point pre-elimination (swiss?)
    for (i, b1) in bot_data.iter().enumerate() {
        for b2 in bot_data[i + 1..].iter() {
            let semaphore = semaphore.clone();
            let permit = semaphore.acquire_owned().await?;

            let bot1 = URL_SAFE.encode(&b1.bot_hash);
            let bot2 = URL_SAFE.encode(&b2.bot_hash);
            let b1_id = b1.id;
            let b2_id = b2.id;

            set.spawn(async move {
                let _permit = permit;
                (
                    b1_id,
                    b2_id,
                    run_game(game_id.game_id.try_into().unwrap(), &[&bot1, &bot2]).await,
                )
            });
        }
    }

    let mut game_points: std::collections::HashMap<i64, (i64, i64)> = HashMap::new();

    set.join_all().await.iter().for_each(|(p1, p2, game_data)| {
        if p1 == p2 {
            let points = game_points.entry(*p1).or_insert((0, 1));
            points.1 += 1;
            return;
        }

        match game_data {
            Ok(1) => {
                {
                    game_points.entry(*p1).or_insert((0, 1)).0 += 1
                };
                {
                    game_points.entry(*p2).or_insert((0, 1))
                };
            }
            Ok(2) => {
                {
                    game_points.entry(*p2).or_insert((0, 1)).0 += 1
                };
                {
                    game_points.entry(*p1).or_insert((0, 1))
                };
            }
            _ => {}
        };
    });

    // record results & mark as closed
    write_turn_results(database, event_id, &game_points).await?;

    Ok(())
}

fn parse_datetime_local_string_as_utc(time: &str) -> anyhow::Result<SystemTime> {
    let datetime = NaiveDateTime::parse_from_str(time, "%Y-%m-%dT%H:%M")?;

    Ok(datetime.and_utc().into())
}
