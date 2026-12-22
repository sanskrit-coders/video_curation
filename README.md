# video_curation

Rust crate and CLI for curating local video repositories and interacting with the YouTube Data API v3 (`google-youtube3` + `yup-oauth2`): channel inspection, comment listing/moderation/replies (`youtube.force-ssl`), video uploads, and playlist management.

## Build & Test

```bash
cargo test --release
cargo build --release
```

## CLI Usage

Default OAuth client and token cache:
- Client secret: `~/gitland/vvasuki-git/sysconf/kunchikA/google/proofing/ocr_app_oauth.json` (`YOUTUBE_OAUTH_CLIENT` override)
- Token cache: `~/gitland/vvasuki-git/sysconf/kunchikA/google/proofing/youtube_tokens.json` (`YOUTUBE_TOKEN_PATH` override)

```bash
# First-time OAuth consent (youtube.force-ssl)
cargo run --release -- auth

# Channel summary
cargo run --release -- whoami

# Check comments awaiting approval
cargo run --release -- comments list --moderation-status heldForReview --limit 50

# Moderate or reply (dry-run first)
cargo run --release -- comments moderate --id <COMMENT_ID> --status published --dry-run
cargo run --release -- comments reply --parent-id <COMMENT_ID> --body-file reply.md --llm-name "<LLM>" --prompt "<PROMPT>" --dry-run

# Local video & subtitle utilities (probe, slides, orientation-fix concat, SRT, Gemini TTS & slide-deck builder)
cargo run --release -- probe video.mp4
cargo run --release -- tts-gen --text "सत्यं वद, धर्मं चर।" --with-chime --output intro.wav
cargo run --release -- slide-clip --image slide.png --audio intro.wav --duration 10.0 --atempo 1.25 --delay-ms 100 --output slide.mp4
cargo run --release -- concat --clip intro.mp4 --clip sideways.mp4:ccw90 --clip outro.mp4 --output merged.mp4
cargo run --release -- deck-build --manifest deck.json --work-dir /tmp/opencode/deck --output merged.mp4 --srt merged.en.srt
cargo run --release -- audio-audit --input merged.mp4
cargo run --release -- srt merge-chunks --chunk c1.json --chunk c2.json --output merged.en.srt
cargo run --release -- srt validate merged.en.srt
```
