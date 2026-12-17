# 🎄 Pubquiz

Single-binary pub quiz server. Guests join on their phones, the host drives the quiz from a browser, a projector shows questions and the leaderboard.

## Run it

```
./pubquiz                      # Windows: pubquiz.exe
```

It prints three URLs (use the laptop's wifi/LAN address, phones must be on the same network):

- `http://<ip>:8080/`            — players (scan the QR code on the projector)
- `http://<ip>:8080/screen`      — projector / TV (fullscreen it)
- `http://<ip>:8080/host?key=…`  — host controls (keep this one private!)

Options: `--port 8080 --db pubquiz.db --host-key SECRET --public-url http://192.168.1.50:8080 --auto --pause 10 --count 10 --bank bank.json --questions my-questions.json`

By default every fresh run (= fresh `pubquiz.db`) draws a **random quiz of `--count` (default 10) questions from the built-in bank** (~540 questions in 14 topics: Harry Potter, Lord of the Rings, Dune, Star Wars, Cars, European sports, sports, history, geography, Christmas, film & TV, music, science, general knowledge; some from Open Trivia DB, CC BY-SA), mixed across topics. The draw is stored in the DB, so a restart keeps the same quiz; delete `pubquiz.db` for a new one. `--bank FILE` swaps in your own bank (same format as `bank.json`, with a `topic` per question); 

### Your own questions

`./pubquiz --questions my-questions.json` runs exactly the questions in that file, in order (if the file doesn't exist, a sample is written there for you to edit). Format:

```json
{ "title": "My Quiz", "points": 1000, "time_limit": 20,
  "questions": [ { "text": "Capital of France?", "options": ["Paris","Rome","Madrid"], "correct": 0, "note": "optional" } ] }
```

2–6 options per question, `correct` is the 0-based index. Use a fresh database (delete `pubquiz.db`, or pass `--db`) when you switch question files.
(`--public-url` fixes the QR code if the auto-detected IP is wrong, e.g. with several network adapters.)
Allow the program through the firewall when Windows/macOS asks.

## Your own questions

Edit `quiz.json` (created on first start if missing), then restart the server:

```json
{ "title": "…", "points": 1000, "time_limit": 20,
  "questions": [ { "text": "…", "options": ["A","B","C"], "correct": 1, "points": 2000, "time_limit": 30, "note": "fun fact shown on reveal" } ] }
```
`correct` is the 0-based index of the right option; `points`, `time_limit` (seconds), `note` are optional per question. 2–6 options.

## Scoring

Correct answer = `points` + up to 50% speed bonus (linear over the time limit). Wrong/no answer = 0.

## Flow

Lobby → Start → (question → Reveal → Next)… → Finish. Game state lives in `pubquiz.db`; if the app crashes just start it again.
"Reset game" in the host page wipes players and scores.

## Build

`cargo build --release` natively, or `./build-all.sh` to cross-compile for Linux/macOS/Windows (needs zig + cargo-zigbuild).

In `--auto` mode the quiz starts by itself `--autostart SECS` (default 30) after the last player joined (each join restarts the countdown; `0` = a Start button instead), with a Ready/Set/Go before question 1, and players/screen count down to the next question. A minute after the final results (`--restart SECS`, 0 disables) the quiz returns to the lobby with the same players and wiped scores, ready for another round (same questions; restart the binary on a fresh DB for a new draw).

## Teams (optional)

Start with `--teams 3` (default team names) or `--teams "Reds,Blues,Greens"` (2–8 teams). Players pick a team when they join; team score is the average of its members' points, shown next to the individual leaderboard. Use a fresh `--db` when switching teams on/off.

## Help

`pubquiz --help` lists every option, `pubquiz --version` prints the version. A man page is included: `man ./pubquiz.1`.
