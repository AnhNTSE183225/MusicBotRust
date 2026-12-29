# MusicBot — Engineering Constitution

This project strictly adheres to `C:\GIT\TECHSTACK\VIBE_CODING_RULES.md` (and `https://github.com/AnhNTSE183225/techstack/blob/main/VIBE_CODING_RULES.md`).

- All build, start, stop, and observability workflows are managed centrally from `C:\GIT\TECHSTACK` (`projects.json` key: `musicbot`, aliases: `mb`, `bot`).
- Never add per-repo `build.*`, `start.*`, `stop.*`, or `observability/` scripts into this repository; run `build mb`, `start mb`, or `stop mb` via `C:\GIT\TECHSTACK`.
- **No hardcoded `.env` values or fallback defaults:** Never hardcode secrets, tokens, API keys, user IDs, credentials, or any other value that belongs in `.env` directly in source code. Do not use hardcoded values as fallbacks for missing or empty environment/config variables — return an error / throw an exception immediately (fail fast and fail closed).
