# AGENTS.md — Pubquiz

Guidance for any agent (or human) working on this repo. Keep this file up to date when decisions change.

## Goal

A pub quiz for a Christmas party. One person (the host) runs the quiz from a laptop; guests join on their
phones and vote live. A projector/TV shows the questions and leaderboard.

Hard requirements:
- Runs on **Linux, macOS and Windows** as a **single self-contained binary** (no installer, no runtime, no internet needed
  at the party — phones only talk to the host laptop over the local wifi).
- Written in **Rust**, must be **cross-compilable**.
- Web based: HTTP server + quiz logic in a browser web app. Participants vote on phones.
- Persistent state in embedded **SQLite** (survives a crash/restart mid-party).

## Decisions / assumptions (override freely)

| Topic | Decision |
|---|---|
| Web framework | `axum` + `tokio` |
| DB | `rusqlite` with `bundled` feature (SQLite compiled in; no system lib). File `pubquiz.db` next to the binary |
| Realtime | Clients **poll** `GET /api/state` every ~1s. Dead simple, robust on flaky wifi, no websockets |
| Frontend | Vanilla HTML/CSS/JS, **embedded in the binary** via `include_str!`. No build step, no CDN, no npm |
| Quiz content | Default: random draw of `--count N` (10) from embedded `bank.json` (~540 qs in 14 topics: hand-written + Open Trivia DB (CC BY-SA, easy/medium only) + Wikipedia-derived fandom facts; each with a `topic`), round-robin over shuffled topics, selection persisted in DB kv (`selection`,`bank_len`) so restarts keep the current round; every new round (auto restart) and every host reset **re-rolls** a fresh draw that avoids the previous round's questions when the bank is big enough. A fixed `--questions` quiz never re-rolls. `--bank FILE` overrides the bank. `--questions FILE` (alias `--quiz`) = fixed user quiz (sample written if missing). |
| Auto mode | `--auto` (+`--pause SECS`, `--restart SECS` default 60, 0=off): hostless; after `finished` the server waits `--restart` s (countdown shown on screen/players), then wipes answers (players kept) and returns to lobby (same questions); `--autostart SECS` (default 30): lobby countdown starts at the first join and restarts on every join, then the quiz starts after a 4s Ready/Set/Go lead-in (`starts_in_ms`; question hidden and answers refused meanwhile); `--autostart 0` = any player presses Start (`POST /api/start`, 403 otherwise); server reveals/advances by timer or when all answered |
| Question type | Multiple choice (2–6 options), one correct answer |
| Scoring | Correct = `points` (default 1000) + speed bonus up to 50% of `points`, linear over the time limit. Wrong/no answer = 0 |
| Players | Join with a unique display name (case-insensitive). A name whose owner lost their token (new phone, cleared storage, server restart) can be taken back: 409 returns `can_reclaim`, client retries with `reclaim:true`, allowed only if that player hasn't polled for 15s (in-memory `seen`); the original token is returned. In auto mode "all answered" only counts active players; identity is a random token kept in the phone's localStorage (refresh/reconnect keeps you) |
| Teams | Optional: `--teams N` (2–8 default Christmas names) or `--teams "Red,Blue,…"`. Players pick a team when joining (none picked → smallest team). Team score = **average** of members' scores. Individual leaderboard stays; `team_board` in state, `team` on `me`/players, `players.team` column (auto-migrated). Without the flag: individual only |
| Auth | Host actions need a host key (random per start unless `--host-key` given), printed in the host URL. Players/screen need nothing |
| Pages | `/` player, `/screen` projector view (shows QR code to join), `/host` host controls |
| Language | English UI |
| Port | 8080 default |

## Game flow (state machine)

`lobby` → `question` → `reveal` → (`question` → `reveal`)* → `finished`

- `lobby`: players join, screen shows QR + player list.
- `question`: question shown, timer runs (server-side clock). Answers accepted until time limit (+1s grace). One answer per
  player, changing the answer before the deadline is allowed (last answer wins; elapsed time is of the latest answer).
- `reveal`: host pressed reveal; correct answer + answer distribution + leaderboard shown. Scores only count revealed questions.
- `finished`: final leaderboard / podium.
- Host can reset (wipes players+answers, back to lobby) and kick players.

## API

Public:
- `GET /` , `/screen`, `/host` — HTML pages. `GET /qr.svg` — QR code of the join URL.
- `POST /api/join` `{name, token?, team?}` → `{token, name}` (409 if name taken by someone else)
- `GET /api/state?token=…` → phase, quiz title, question (without answer unless revealed), time left, my answer/score/rank, leaderboard
- `POST /api/answer` `{token, choice}`

Host (header `X-Host-Key`):
- `GET /api/host/state` → full state incl. correct answer, players, answer counts
- `POST /api/host/start | reveal | next | reset`, `POST /api/host/kick {id}`

## Layout

- `Cargo.toml`, `src/main.rs` (server, sqlite, game logic), `web/{player,screen,host}.html` + `web/style.css` (embedded)
- `bank.json` — question bank (embedded); `quiz.json` — sample fixed quiz for `--questions`
- `pubquiz.1` — man page (keep in sync with the `HELP` const in `src/main.rs`; shipped in every archive)
- `build-all.sh` — cross compile to all targets into `dist/`
- `README.md` — how to run during the party

## Conventions

- Keep dependencies minimal (cross-compile pain grows with every C dependency; only SQLite is C).
- Never trust the client: correctness, timing and scoring are computed on the server only.
- Never leak the correct answer to players before `reveal`.
- All frontend text is inserted via `textContent` (player names are user input → no XSS).
- Verify with `cargo build`, `cargo clippy`, and an end-to-end curl smoke test before calling something done.

## Cross compiling

Preferred: `cargo-zigbuild` (zig acts as the C compiler for bundled SQLite) — see `build-all.sh`.
Targets: `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `x86_64-pc-windows-gnu`, `aarch64-apple-darwin`, `x86_64-apple-darwin`.
Fallback: build natively on each OS (`cargo build --release`), or `cross`.
