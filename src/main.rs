use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse},
    routing::{get, post},
    Json, Router,
};
use rand::{distributions::Alphanumeric, Rng};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{atomic::{AtomicI64, Ordering}, Arc, Mutex, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const DEFAULT_QUIZ: &str = include_str!("../quiz.json");
const DEFAULT_BANK: &str = include_str!("../bank.json");
const PLAYER_HTML: &str = include_str!("../web/player.html");
const SCREEN_HTML: &str = include_str!("../web/screen.html");
const HOST_HTML: &str = include_str!("../web/host.html");
const STYLE_CSS: &str = include_str!("../web/style.css");

// ---------- quiz model ----------

#[derive(Deserialize, Clone)]
struct Quiz {
    title: String,
    #[serde(default = "d_points")]
    points: i64,
    #[serde(default = "d_time")]
    time_limit: u64,
    questions: Vec<Question>,
}

#[derive(Deserialize, Clone)]
struct Question {
    text: String,
    options: Vec<String>,
    correct: usize,
    points: Option<i64>,
    time_limit: Option<u64>,
    note: Option<String>,
    topic: Option<String>,
}

fn d_points() -> i64 {
    1000
}
fn d_time() -> u64 {
    20
}

impl Quiz {
    fn validate(&self) -> Result<(), String> {
        if self.questions.is_empty() {
            return Err("quiz has no questions".into());
        }
        for (i, q) in self.questions.iter().enumerate() {
            if !(2..=6).contains(&q.options.len()) {
                return Err(format!("question {}: needs 2-6 options", i + 1));
            }
            if q.correct >= q.options.len() {
                return Err(format!("question {}: `correct` is out of range (0-based index)", i + 1));
            }
        }
        Ok(())
    }
    fn pts(&self, q: usize) -> i64 {
        self.questions[q].points.unwrap_or(self.points)
    }
    fn limit_ms(&self, q: usize) -> i64 {
        self.questions[q].time_limit.unwrap_or(self.time_limit) as i64 * 1000
    }
}

// ---------- app state ----------

struct App {
    quiz: RwLock<Arc<Quiz>>,
    /// full question bank + draw size; None when a fixed quiz file is used
    bank: Option<(Quiz, usize)>,
    /// last time each player token was seen (in memory; empty after a restart)
    seen: Mutex<HashMap<String, Instant>>,
    db: Mutex<Connection>,
    host_key: String,
    join_url: String,
    auto: bool,
    pause_ms: i64,
    restart_ms: i64,
    autostart_ms: i64,
    lead_ms: i64,
    last_join: AtomicI64,
    teams: Vec<String>,
}

impl App {
    fn quiz(&self) -> Arc<Quiz> {
        self.quiz.read().unwrap().clone()
    }
    fn touch(&self, token: &str) {
        self.seen.lock().unwrap().insert(token.to_string(), Instant::now());
    }
    fn is_active(&self, token: &str) -> bool {
        self.seen.lock().unwrap().get(token).is_some_and(|t| t.elapsed() < ACTIVE_FOR)
    }
    /// Draw a fresh set of questions from the bank (avoiding the previous set if the bank is big enough).
    /// Caller holds the db lock. No-op for fixed quizzes.
    fn reroll(&self, c: &Connection) {
        let Some((bank, n)) = &self.bank else { return };
        let prev: Vec<usize> = kv_get(c, "selection").map(|v| v.split(',').filter_map(|x| x.parse().ok()).collect()).unwrap_or_default();
        let sel = pick_questions(&bank.questions, *n, &prev);
        let _ = kv_set(c, "selection", &sel.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(","));
        let mut q = bank.clone();
        q.questions = sel.iter().map(|&i| bank.questions[i].clone()).collect();
        *self.quiz.write().unwrap() = Arc::new(q);
    }
}

type Shared = Arc<App>;
/// A player not heard from for this long counts as gone (their name may be reclaimed).
const ACTIVE_FOR: Duration = Duration::from_secs(15);
type Res = Result<Json<Value>, (StatusCode, Json<Value>)>;

fn err(code: StatusCode, msg: &str) -> (StatusCode, Json<Value>) {
    (code, Json(json!({ "error": msg })))
}
fn internal<E: std::fmt::Display>(e: E) -> (StatusCode, Json<Value>) {
    eprintln!("internal error: {e}");
    err(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}

struct Game {
    phase: String,
    q: usize,
    started_ms: i64,
}

fn init_db(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE IF NOT EXISTS kv(key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS players(
            id INTEGER PRIMARY KEY, token TEXT NOT NULL UNIQUE,
            name TEXT NOT NULL UNIQUE COLLATE NOCASE, created_ms INTEGER NOT NULL,
            team INTEGER);
         CREATE TABLE IF NOT EXISTS answers(
            player_id INTEGER NOT NULL, q_index INTEGER NOT NULL,
            choice INTEGER NOT NULL, elapsed_ms INTEGER NOT NULL,
            PRIMARY KEY(player_id, q_index));",
    )?;
    // databases created before teams existed: add the column (error = already there)
    let _ = c.execute("ALTER TABLE players ADD COLUMN team INTEGER", []);
    Ok(())
}

fn kv_get(c: &Connection, k: &str) -> Option<String> {
    c.query_row("SELECT value FROM kv WHERE key=?1", [k], |r| r.get(0)).optional().ok().flatten()
}
fn kv_set(c: &Connection, k: &str, v: &str) -> rusqlite::Result<()> {
    c.execute("INSERT INTO kv(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![k, v])?;
    Ok(())
}

fn load_game(c: &Connection, quiz: &Quiz) -> Game {
    let mut g = Game {
        phase: kv_get(c, "phase").unwrap_or_else(|| "lobby".into()),
        q: kv_get(c, "q").and_then(|s| s.parse().ok()).unwrap_or(0),
        started_ms: kv_get(c, "started_ms").and_then(|s| s.parse().ok()).unwrap_or(0),
    };
    if g.q >= quiz.questions.len() {
        // quiz.json was shortened between runs
        g = Game { phase: "lobby".into(), q: 0, started_ms: 0 };
    }
    g
}

fn save_game(c: &Connection, g: &Game) -> rusqlite::Result<()> {
    kv_set(c, "phase", &g.phase)?;
    kv_set(c, "q", &g.q.to_string())?;
    kv_set(c, "started_ms", &g.started_ms.to_string())
}

struct Row {
    id: i64,
    name: String,
    score: i64,
    correct: i64,
    team: Option<usize>,
}

/// Leaderboard over revealed questions only, sorted by score desc then name.
fn leaderboard(c: &Connection, quiz: &Quiz, g: &Game) -> rusqlite::Result<Vec<Row>> {
    let revealed = |qi: usize| qi < g.q || (qi == g.q && (g.phase == "reveal" || g.phase == "finished"));
    let mut rows: Vec<Row> = Vec::new();
    let mut idx: HashMap<i64, usize> = HashMap::new();
    let mut st = c.prepare("SELECT id, name, team FROM players")?;
    for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?)))? {
        let (id, name, team) = r?;
        idx.insert(id, rows.len());
        rows.push(Row { id, name, score: 0, correct: 0, team: team.map(|t| t as usize) });
    }
    let mut st = c.prepare("SELECT player_id, q_index, choice, elapsed_ms FROM answers")?;
    for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?)))? {
        let (pid, qi, choice, elapsed) = r?;
        let (Some(&ri), true) = (idx.get(&pid), qi >= 0 && (qi as usize) < quiz.questions.len()) else { continue };
        let qi = qi as usize;
        if !revealed(qi) || choice as usize != quiz.questions[qi].correct {
            continue;
        }
        let pts = quiz.pts(qi);
        let frac = 1.0 - (elapsed as f64 / quiz.limit_ms(qi) as f64).clamp(0.0, 1.0);
        rows[ri].score += pts + (pts as f64 * 0.5 * frac).round() as i64;
        rows[ri].correct += 1;
    }
    rows.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Ok(rows)
}

/// Team standings: average score per member (fair for uneven teams), best first.
fn team_table(app: &App, rows: &[Row]) -> Vec<Value> {
    let mut t: Vec<(usize, i64, i64)> = (0..app.teams.len()).map(|i| (i, 0, 0)).collect();
    for r in rows {
        if let Some(i) = r.team.filter(|&i| i < t.len()) {
            t[i].1 += r.score;
            t[i].2 += 1;
        }
    }
    let mut v: Vec<(usize, i64, i64)> = t.into_iter().map(|(i, sum, n)| (i, if n > 0 { (sum as f64 / n as f64).round() as i64 } else { 0 }, n)).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)).then(a.0.cmp(&b.0)));
    v.iter().map(|&(i, score, n)| {
        let rank = v.iter().position(|x| x.1 == score).unwrap() + 1;
        json!({ "idx": i, "name": app.teams[i], "rank": rank, "score": score, "members": n })
    }).collect()
}

fn rank_of(rows: &[Row], i: usize) -> usize {
    // standard competition ranking (ties share a rank)
    rows.iter().position(|r| r.score == rows[i].score).unwrap() + 1
}

fn build_state(app: &App, token: Option<&str>, host: bool) -> Result<Value, rusqlite::Error> {
    let c = app.db.lock().unwrap();
    let quiz = &*app.quiz();
    let g = load_game(&c, quiz);
    let rows = leaderboard(&c, quiz, &g)?;
    let now = now_ms();
    let in_q = g.phase == "question" || g.phase == "reveal";

    let mut st = json!({
        "phase": g.phase,
        "title": quiz.title,
        "total": quiz.questions.len(),
        "q_index": g.q,
        "player_count": rows.len(),
        "server_ms": now,
        "auto": app.auto,
        "autostart": app.auto && app.autostart_ms > 0,
        "teams": app.teams,
    });
    if !app.teams.is_empty() {
        st["team_board"] = json!(team_table(app, &rows));
    }

    if in_q {
        let q = &quiz.questions[g.q];
        let left = (g.started_ms + quiz.limit_ms(g.q) - now).clamp(0, quiz.limit_ms(g.q));
        let get_ready = g.phase == "question" && g.started_ms > now;
        if get_ready {
            st["starts_in_ms"] = json!(g.started_ms - now);
        }
        if !get_ready || host {
        st["question"] = json!({ "text": q.text, "topic": q.topic, "options": q.options, "points": quiz.pts(g.q), "time_limit_ms": quiz.limit_ms(g.q) });
        }
        st["time_left_ms"] = json!(if g.phase == "question" { left } else { 0 });
        st["closed"] = json!(g.phase != "question" || left == 0);
        let answered: i64 = c.query_row("SELECT COUNT(*) FROM answers WHERE q_index=?1", [g.q as i64], |r| r.get(0))?;
        st["answered"] = json!(answered);
        if g.phase == "reveal" {
            let mut counts = vec![0i64; q.options.len()];
            let mut s = c.prepare("SELECT choice, COUNT(*) FROM answers WHERE q_index=?1 GROUP BY choice")?;
            for r in s.query_map([g.q as i64], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
                let (ch, n) = r?;
                if (ch as usize) < counts.len() {
                    counts[ch as usize] = n;
                }
            }
            let rv = kv_get(&c, "revealed_ms").and_then(|s| s.parse::<i64>().ok()).unwrap_or(now);
            st["next_in_ms"] = json!((rv + app.pause_ms - now).max(0));
            st["reveal"] = json!({ "correct": q.correct, "counts": counts, "note": q.note });
        }
    }

    if g.phase == "reveal" || g.phase == "finished" {
        let n = if g.phase == "finished" { 50 } else { 10 };
        let lb: Vec<Value> = rows.iter().enumerate().take(n)
            .map(|(i, r)| json!({ "rank": rank_of(&rows, i), "name": r.name, "score": r.score, "correct": r.correct, "team": r.team }))
            .collect();
        st["leaderboard"] = json!(lb);
    }
    if g.phase == "finished" && app.auto && app.restart_ms > 0 {
        let fin = kv_get(&c, "finished_ms").and_then(|s| s.parse::<i64>().ok()).unwrap_or(now);
        st["restart_in_ms"] = json!((fin + app.restart_ms - now).max(0));
    }
    if g.phase == "lobby" {
        st["names"] = json!(rows.iter().map(|r| r.name.clone()).collect::<Vec<_>>());
        if app.auto && app.autostart_ms > 0 && !rows.is_empty() {
            st["start_in_ms"] = json!((app.last_join.load(Ordering::Relaxed) + app.autostart_ms - now).max(0));
        }
    }

    if let Some(tok) = token {
        let me: Option<(i64, String)> = c
            .query_row("SELECT id, name FROM players WHERE token=?1", [tok], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((id, name)) = me {
            let ans: Option<i64> = c
                .query_row("SELECT choice FROM answers WHERE player_id=?1 AND q_index=?2", params![id, g.q as i64], |r| r.get(0))
                .optional()?;
            let pos = rows.iter().position(|r| r.id == id).unwrap();
            let mut m = json!({ "name": name, "team": rows[pos].team, "answer": if in_q { json!(ans) } else { Value::Null },
                                "score": rows[pos].score, "rank": rank_of(&rows, pos) });
            if g.phase == "reveal" {
                let correct = ans.map(|a| a as usize) == Some(quiz.questions[g.q].correct);
                m["correct"] = json!(correct);
            }
            st["me"] = m;
        }
    }

    if host {
        if in_q {
            st["correct"] = json!(quiz.questions[g.q].correct);
        }
        let mut answered_ids = std::collections::HashSet::new();
        let mut s = c.prepare("SELECT player_id FROM answers WHERE q_index=?1")?;
        for r in s.query_map([g.q as i64], |r| r.get::<_, i64>(0))? {
            answered_ids.insert(r?);
        }
        st["players"] = json!(rows.iter().map(|r| json!({
            "id": r.id, "name": r.name, "team": r.team, "score": r.score, "answered": answered_ids.contains(&r.id)
        })).collect::<Vec<_>>());
        st["join_url"] = json!(app.join_url);
    }
    Ok(st)
}

// ---------- handlers ----------

fn page(html: &'static str) -> impl IntoResponse {
    ([(header::CACHE_CONTROL, "no-store")], Html(html))
}

#[derive(Deserialize)]
struct StateQ {
    token: Option<String>,
}

async fn state(State(app): State<Shared>, Query(q): Query<StateQ>) -> Res {
    if let Some(t) = q.token.as_deref() { app.touch(t); }
    build_state(&app, q.token.as_deref(), false).map(Json).map_err(internal)
}

#[derive(Deserialize)]
struct JoinReq {
    name: String,
    token: Option<String>,
    team: Option<usize>,
    /// take over a name whose owner has gone quiet (lost phone session)
    #[serde(default)]
    reclaim: bool,
}

async fn join(State(app): State<Shared>, Json(req): Json<JoinReq>) -> Res {
    let name: String = req.name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() || name.chars().count() > 24 {
        return Err(err(StatusCode::BAD_REQUEST, "Name must be 1-24 characters"));
    }
    let c = app.db.lock().unwrap();
    if let Some(tok) = req.token.as_deref() {
        let existing: Option<String> = c.query_row("SELECT name FROM players WHERE token=?1", [tok], |r| r.get(0)).optional().map_err(internal)?;
        if let Some(n) = existing {
            app.touch(tok);
            return Ok(Json(json!({ "token": tok, "name": n })));
        }
    }
    if req.reclaim {
        let owner: Option<String> = c.query_row("SELECT token FROM players WHERE name=?1", [&name], |r| r.get(0)).optional().map_err(internal)?;
        if let Some(tok) = owner {
            if app.is_active(&tok) {
                return Err(err(StatusCode::CONFLICT, "That player is still connected on another device"));
            }
            app.touch(&tok);
            let n: String = c.query_row("SELECT name FROM players WHERE token=?1", [&tok], |r| r.get(0)).map_err(internal)?;
            return Ok(Json(json!({ "token": tok, "name": n })));
        }
    }
    let team: Option<i64> = if app.teams.is_empty() {
        None
    } else {
        match req.team {
            Some(t) if t < app.teams.len() => Some(t as i64),
            Some(_) => return Err(err(StatusCode::BAD_REQUEST, "Unknown team")),
            None => {
                // no choice made: smallest team (first on ties)
                let mut n = vec![0i64; app.teams.len()];
                let mut st = c.prepare("SELECT team FROM players WHERE team IS NOT NULL").map_err(internal)?;
                for t in st.query_map([], |r| r.get::<_, i64>(0)).map_err(internal)? {
                    if let Some(x) = n.get_mut(t.map_err(internal)? as usize) {
                        *x += 1;
                    }
                }
                (0..n.len()).min_by_key(|&i| n[i]).map(|i| i as i64)
            }
        }
    };
    let token: String = rand::thread_rng().sample_iter(&Alphanumeric).take(24).map(char::from).collect();
    match c.execute("INSERT INTO players(token,name,created_ms,team) VALUES(?1,?2,?3,?4)", params![token, name, now_ms(), team]) {
        Ok(_) => {
            app.touch(&token);
            app.last_join.store(now_ms(), Ordering::Relaxed);
            Ok(Json(json!({ "token": token, "name": name })))
        }
        Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::ConstraintViolation => {
            Err((StatusCode::CONFLICT, Json(json!({ "error": "That name is already taken", "can_reclaim": true }))))
        }
        Err(e) => Err(internal(e)),
    }
}

#[derive(Deserialize)]
struct StartReq {
    token: String,
}

#[derive(Deserialize)]
struct AnswerReq {
    token: String,
    choice: i64,
}

async fn answer(State(app): State<Shared>, Json(req): Json<AnswerReq>) -> Res {
    let c = app.db.lock().unwrap();
    let quiz = app.quiz();
    let g = load_game(&c, &quiz);
    let pid: Option<i64> = c.query_row("SELECT id FROM players WHERE token=?1", [&req.token], |r| r.get(0)).optional().map_err(internal)?;
    let Some(pid) = pid else { return Err(err(StatusCode::UNAUTHORIZED, "Unknown player, please rejoin")) };
    if g.phase != "question" {
        return Err(err(StatusCode::CONFLICT, "No question is open"));
    }
    let now = now_ms();
    let limit = quiz.limit_ms(g.q);
    if now < g.started_ms {
        return Err(err(StatusCode::CONFLICT, "Get ready, the question hasn't started yet"));
    }
    if now > g.started_ms + limit + 1000 {
        return Err(err(StatusCode::CONFLICT, "Too late!"));
    }
    if req.choice < 0 || req.choice as usize >= quiz.questions[g.q].options.len() {
        return Err(err(StatusCode::BAD_REQUEST, "Invalid choice"));
    }
    let elapsed = (now - g.started_ms).clamp(0, limit);
    c.execute(
        "INSERT OR REPLACE INTO answers(player_id,q_index,choice,elapsed_ms) VALUES(?1,?2,?3,?4)",
        params![pid, g.q as i64, req.choice, elapsed],
    ).map_err(internal)?;
    Ok(Json(json!({ "ok": true })))
}

fn check_host(app: &App, h: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    match h.get("x-host-key").and_then(|v| v.to_str().ok()) {
        Some(k) if k == app.host_key => Ok(()),
        _ => Err(err(StatusCode::UNAUTHORIZED, "Bad host key")),
    }
}

async fn host_state(State(app): State<Shared>, h: HeaderMap) -> Res {
    check_host(&app, &h)?;
    build_state(&app, None, true).map(Json).map_err(internal)
}

#[derive(Deserialize)]
struct KickReq {
    id: i64,
}

async fn player_start(State(app): State<Shared>, Json(req): Json<StartReq>) -> Res {
    if !app.auto || app.autostart_ms > 0 {
        return Err(err(StatusCode::FORBIDDEN, "The quiz starts by itself once the countdown ends"));
    }
    let c = app.db.lock().unwrap();
    let known: Option<i64> = c.query_row("SELECT id FROM players WHERE token=?1", [&req.token], |r| r.get(0)).optional().map_err(internal)?;
    if known.is_none() {
        return Err(err(StatusCode::UNAUTHORIZED, "Unknown player, please rejoin"));
    }
    let quiz = app.quiz();
    let g = load_game(&c, &quiz);
    if g.phase != "lobby" {
        return Err(err(StatusCode::CONFLICT, "Quiz already started"));
    }
    save_game(&c, &Game { phase: "question".into(), q: 0, started_ms: now_ms() + app.lead_ms }).map_err(internal)?;
    Ok(Json(json!({ "ok": true })))
}

/// Auto mode: reveal when everyone answered or time is up, then move on after the pause.
fn tick(app: &App) -> rusqlite::Result<()> {
    let c = app.db.lock().unwrap();
    let quiz = app.quiz();
    let mut g = load_game(&c, &quiz);
    let now = now_ms();
    match g.phase.as_str() {
        "question" => {
            // only players who are still connected must answer (so a left phone doesn't stall the quiz)
            let mut st = c.prepare("SELECT p.token, EXISTS(SELECT 1 FROM answers a WHERE a.player_id=p.id AND a.q_index=?1) FROM players p")?;
            let (mut players, mut answered, mut any_active) = (0i64, 0i64, false);
            for row in st.query_map([g.q as i64], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))? {
                let (tok, done) = row?;
                if done { answered += 1; }
                let act = app.is_active(&tok);
                any_active |= act;
                if done || act { players += 1; }
            }
            drop(st);
            let over = now >= g.started_ms + quiz.limit_ms(g.q) + 1000;
            if now >= g.started_ms && (over || (any_active && answered >= players)) {
                g.phase = "reveal".into();
                kv_set(&c, "revealed_ms", &now.to_string())?;
                save_game(&c, &g)?;
            }
        }
        "reveal" => {
            let rv = kv_get(&c, "revealed_ms").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
            if rv < g.started_ms {
                // revealed by hand or before a restart: start the pause now
                kv_set(&c, "revealed_ms", &now.to_string())?;
            } else if now >= rv + app.pause_ms {
                if g.q + 1 < quiz.questions.len() {
                    g = Game { phase: "question".into(), q: g.q + 1, started_ms: now };
                } else {
                    g.phase = "finished".into();
                    kv_set(&c, "finished_ms", &now.to_string())?;
                }
                save_game(&c, &g)?;
            }
        }
        "finished" if app.restart_ms > 0 => {
            let fin = kv_get(&c, "finished_ms").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
            if fin < g.started_ms {
                kv_set(&c, "finished_ms", &now.to_string())?;
            } else if now >= fin + app.restart_ms {
                // new round: keep the players, wipe the answers, back to the lobby
                c.execute_batch("DELETE FROM answers;")?;
                app.reroll(&c);
                app.last_join.store(now, Ordering::Relaxed);
                save_game(&c, &Game { phase: "lobby".into(), q: 0, started_ms: 0 })?;
            }
        }
        "lobby" if app.auto && app.autostart_ms > 0 => {
            // start once nobody has joined for `autostart` seconds (each join restarts the countdown)
            let n: i64 = c.query_row("SELECT COUNT(*) FROM players", [], |r| r.get(0))?;
            if n > 0 && now >= app.last_join.load(Ordering::Relaxed) + app.autostart_ms {
                let mut st = c.prepare("SELECT token FROM players")?;
                let toks: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
                drop(st);
                if toks.iter().any(|t| app.is_active(t)) {
                    save_game(&c, &Game { phase: "question".into(), q: 0, started_ms: now + app.lead_ms })?;
                } else {
                    // everyone has left: wait again
                    app.last_join.store(now, Ordering::Relaxed);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

async fn host_action(
    State(app): State<Shared>,
    h: HeaderMap,
    axum::extract::Path(action): axum::extract::Path<String>,
    body: Option<Json<KickReq>>,
) -> Res {
    check_host(&app, &h)?;
    let c = app.db.lock().unwrap();
    let quiz = app.quiz();
    let mut g = load_game(&c, &quiz);
    let total = quiz.questions.len();
    let bad = |m: &str| Err(err(StatusCode::CONFLICT, m));
    match action.as_str() {
        "start" => {
            if g.phase != "lobby" { return bad("Quiz already started"); }
            g = Game { phase: "question".into(), q: 0, started_ms: now_ms() };
        }
        "reveal" => {
            if g.phase != "question" { return bad("No open question"); }
            g.phase = "reveal".into();
            kv_set(&c, "revealed_ms", &now_ms().to_string()).map_err(internal)?;
        }
        "next" => {
            if g.phase != "reveal" { return bad("Reveal the answer first"); }
            if g.q + 1 < total {
                g = Game { phase: "question".into(), q: g.q + 1, started_ms: now_ms() };
            } else {
                g.phase = "finished".into();
            }
        }
        "reset" => {
            c.execute_batch("DELETE FROM answers; DELETE FROM players;").map_err(internal)?;
            app.seen.lock().unwrap().clear();
            app.reroll(&c);
            g = Game { phase: "lobby".into(), q: 0, started_ms: 0 };
        }
        "kick" => {
            let Some(Json(k)) = body else { return Err(err(StatusCode::BAD_REQUEST, "missing id")) };
            c.execute("DELETE FROM answers WHERE player_id=?1", [k.id]).map_err(internal)?;
            c.execute("DELETE FROM players WHERE id=?1", [k.id]).map_err(internal)?;
        }
        _ => return Err(err(StatusCode::NOT_FOUND, "unknown action")),
    }
    save_game(&c, &g).map_err(internal)?;
    Ok(Json(json!({ "ok": true, "phase": g.phase })))
}

async fn qr(State(app): State<Shared>) -> impl IntoResponse {
    let svg = qrcode::QrCode::new(app.join_url.as_bytes())
        .map(|c| c.render::<qrcode::render::svg::Color>().min_dimensions(300, 300).quiet_zone(true).build())
        .unwrap_or_default();
    ([(header::CONTENT_TYPE, "image/svg+xml")], svg)
}

// ---------- main ----------

fn lan_ip() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("8.8.8.8:80").map(|_| s)) // no packet is sent
        .and_then(|s| s.local_addr())
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "localhost".into())
}

fn load_quiz(src: &str, name: &str) -> Quiz {
    let quiz: Quiz = serde_json::from_str(src).unwrap_or_else(|e| { eprintln!("{name}: invalid JSON: {e}"); std::process::exit(1) });
    if let Err(e) = quiz.validate() {
        eprintln!("{name}: {e}");
        std::process::exit(1);
    }
    quiz
}

/// Pick `n` question indices, spread round-robin over shuffled topics, then shuffle the order.
fn pick_questions(qs: &[Question], n: usize, exclude: &[usize]) -> Vec<usize> {
    use rand::seq::SliceRandom;
    let mut rng = rand::thread_rng();
    // skip the previous round's questions when enough others remain
    let skip = |i: usize| qs.len() - exclude.len().min(qs.len()) >= n && exclude.contains(&i);
    let mut by_topic: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, q) in qs.iter().enumerate() {
        if skip(i) { continue; }
        by_topic.entry(q.topic.clone().unwrap_or_default()).or_default().push(i);
    }
    let mut groups: Vec<Vec<usize>> = by_topic.into_values().collect();
    for g in groups.iter_mut() { g.shuffle(&mut rng); }
    groups.shuffle(&mut rng);
    let mut out = Vec::new();
    'outer: loop {
        let mut any = false;
        for g in groups.iter_mut() {
            if let Some(i) = g.pop() {
                out.push(i);
                any = true;
                if out.len() >= n { break 'outer; }
            }
        }
        if !any { break; }
    }
    out.shuffle(&mut rng);
    out
}

const HELP: &str = "pubquiz - a pub quiz server for parties. Players join on their phones.

USAGE:
    pubquiz [OPTIONS]

OPTIONS:
    --port N            HTTP port (default 8080)
    --questions FILE    Use your own fixed quiz (JSON). A sample is written if FILE is missing
                        (alias: --quiz)
    --count N           Random questions to draw from the built-in bank (default 10)
    --bank FILE         Use your own question bank instead of the built-in one
    --db FILE           SQLite state file (default pubquiz.db). Use a fresh file for a new quiz
    --host-key KEY      Host password for /host (default: random, printed at start)
    --public-url URL    Address shown in the QR code, e.g. http://192.168.1.20:8080
    --auto              Hostless mode: any player presses Start, questions advance by timer
    --pause SECS        Auto mode: seconds to show each answer (default 10)
    --autostart SECS    Auto mode: start the quiz SECS after the last player joined (default 30;
                        every new join restarts the countdown; 0 = players press Start instead)
    --restart SECS      Auto mode: seconds after the final result before a new round
                        (default 60, 0 = never)
    --teams N|NAMES     Enable teams: N (2-8) default names, or a comma list \"Red,Blue,Green\"
    -h, --help          Show this help
    -V, --version       Show version

PAGES:  /  players    /screen  projector    /host?key=KEY  host controls
";

fn usage() -> ! {
    eprintln!("{}", HELP.lines().take(4).collect::<Vec<_>>().join("\n"));
    eprintln!("Run with --help for all options.");
    std::process::exit(2)
}

#[tokio::main]
async fn main() {
    let (mut port, mut db_path) = (8080u16, "pubquiz.db".to_string());
    let (mut quiz_path, mut bank_path, mut n_pick) = (None::<String>, None::<String>, 10usize);
    let (mut host_key, mut public_url) = (None::<String>, None::<String>);
    let (mut auto, mut pause_s) = (false, 10i64);
    let mut restart_s = 60i64;
    let mut autostart_s = 30i64;
    let mut teams: Vec<String> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| usage());
        match a.as_str() {
            "--port" => port = val().parse().unwrap_or_else(|_| usage()),
            "--questions" | "--quiz" => quiz_path = Some(val()),
            "--bank" => bank_path = Some(val()),
            "--count" => n_pick = val().parse().unwrap_or_else(|_| usage()),
            "--db" => db_path = val(),
            "--host-key" => host_key = Some(val()),
            "--public-url" => public_url = Some(val()),
            "--auto" => auto = true,
            "--teams" => {
                let v = val();
                teams = if let Ok(n) = v.parse::<usize>() {
                    const D: [&str; 8] = ["Reindeer 🦌", "Elves 🧝", "Snowmen ⛄", "Grinches 💚", "Santas 🎅", "Penguins 🐧", "Gingerbread 🍪", "Mistletoe 🌿"];
                    D.iter().take(n.clamp(0, 8)).map(|s| s.to_string()).collect()
                } else {
                    v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
                };
                if teams.len() == 1 || teams.len() > 8 {
                    eprintln!("--teams needs 2-8 teams");
                    std::process::exit(2);
                }
            }
            "--autostart" => autostart_s = val().parse().unwrap_or_else(|_| usage()),
            "--restart" => restart_s = val().parse().unwrap_or_else(|_| usage()),
            "--pause" => pause_s = val().parse().unwrap_or_else(|_| usage()),
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0)
            }
            "-V" | "--version" => {
                println!("pubquiz {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0)
            }
            _ => usage(),
        }
    }

    let db = Connection::open(&db_path).expect("cannot open database");
    init_db(&db).expect("cannot init database");

    let mut bank_src: Option<(Quiz, usize)> = None;
    let quiz: Quiz = if let Some(qp) = &quiz_path {
        // fixed, hand-written quiz
        if !std::path::Path::new(qp).exists() {
            std::fs::write(qp, DEFAULT_QUIZ).expect("cannot write sample quiz");
            println!("Wrote sample quiz to {qp} — edit it to make your own!");
        }
        load_quiz(&std::fs::read_to_string(qp).expect("cannot read quiz file"), qp)
    } else {
        // random quiz from the question bank; selection is stored in the DB so a restart keeps the same quiz
        let (src, name) = match &bank_path {
            Some(bp) => (std::fs::read_to_string(bp).expect("cannot read bank file"), bp.as_str()),
            None => (DEFAULT_BANK.to_string(), "built-in bank"),
        };
        let mut bank = load_quiz(&src, name);
        bank_src = Some((bank.clone(), n_pick));
        let saved: Option<Vec<usize>> = kv_get(&db, "selection")
            .filter(|_| kv_get(&db, "bank_len").as_deref() == Some(&bank.questions.len().to_string()))
            .map(|v| v.split(',').filter_map(|x| x.parse().ok()).collect())
            .filter(|v: &Vec<usize>| !v.is_empty() && v.iter().all(|&i| i < bank.questions.len()));
        let sel = saved.unwrap_or_else(|| {
            let sel = pick_questions(&bank.questions, n_pick, &[]);
            let _ = kv_set(&db, "selection", &sel.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(","));
            let _ = kv_set(&db, "bank_len", &bank.questions.len().to_string());
            sel
        });
        bank.questions = sel.iter().map(|&i| bank.questions[i].clone()).collect();
        bank
    };

    let n_questions = quiz.questions.len();

    let host_key = host_key.unwrap_or_else(|| rand::thread_rng().sample_iter(&Alphanumeric).take(8).map(char::from).collect());
    let base = public_url.unwrap_or_else(|| format!("http://{}:{}", lan_ip(), port)).trim_end_matches('/').to_string();
    let app = Arc::new(App { quiz: RwLock::new(Arc::new(quiz)), bank: bank_src, seen: Mutex::new(HashMap::new()), db: Mutex::new(db), host_key: host_key.clone(), join_url: base.clone(), auto, pause_ms: pause_s * 1000, restart_ms: restart_s * 1000, autostart_ms: autostart_s * 1000, lead_ms: if auto { 4000 } else { 0 }, last_join: AtomicI64::new(now_ms()), teams });
    if auto {
        let a = app.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                if let Err(e) = tick(&a) { eprintln!("auto tick failed: {e}"); }
            }
        });
    }

    let router = Router::new()
        .route("/", get(|| async { page(PLAYER_HTML) }))
        .route("/screen", get(|| async { page(SCREEN_HTML) }))
        .route("/host", get(|| async { page(HOST_HTML) }))
        .route("/style.css", get(|| async { ([(header::CONTENT_TYPE, "text/css")], STYLE_CSS) }))
        .route("/qr.svg", get(qr))
        .route("/api/state", get(state))
        .route("/api/join", post(join))
        .route("/api/answer", post(answer))
        .route("/api/start", post(player_start))
        .route("/api/host/state", get(host_state))
        .route("/api/host/:action", post(host_action))
        .with_state(app);

    println!("\n🎄 Pubquiz running ({n_questions} questions)");
    println!("   Players join : {base}/");
    println!("   Projector    : {base}/screen");
    if auto {
        println!("   AUTO MODE    : starts {autostart_s}s after the last player joined (0 = any player presses Start); questions advance by themselves ({pause_s}s pause after each answer)");
    }
    println!("   HOST CONTROLS: {base}/host?key={host_key}\n");

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await.unwrap_or_else(|e| {
        eprintln!("cannot bind port {port}: {e}");
        std::process::exit(1)
    });
    axum::serve(listener, router).await.unwrap();
}
