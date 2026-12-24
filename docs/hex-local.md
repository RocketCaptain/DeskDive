# Hex local speech (experimental fork)

DeskDive can use Hex directly, without a separate HTTP bridge. Install Hex from the publisher at <https://anoma.ly/hex>, open it, and finish its first-run speech-model setup. In DeskDive's Models screen add the **Hex (local)** provider, then bind Speech to that provider. Press `i` from the provider form to open the official installation page. No program is installed automatically. Test the provider to verify the authenticated local API before use.

Equivalent configuration:

```toml
[providers.hex]
kind = "hex-local"
model = "parakeet_unified_en"
transcription_language = "en"

[routing]
speech = "hex"
```

Keep the other existing routing entries. The model and language are optional, defaulting to Parakeet Unified English and English. Select a model already available in Hex; DeskDive does not download or modify Hex's models or dictation preferences. For local API v2, it reads the running application's discovery file on each request and sends only mono WAV segments to authenticated IPv4 loopback. No manual token, proxy, or redirect is used. The request has a 40-second total deadline including a single bounded retry on transient local gateway errors; cancellation cannot commit a stale transcript. Hex may finish an already accepted native inference after client cancellation, as documented in the Hex API.

The existing OpenAI-compatible and Whisper speech providers remain available; choose one instead of Hex whenever desired. The existing desktop action confirmation and physical-user-input safety gates are unchanged. A transport failure that cannot be recovered is surfaced in the session rather than silently replaying desktop actions.

References: [Hex](https://github.com/anomalyco/hex) and its [local transcription protocol](https://github.com/anomalyco/hex/blob/dev/docs/specs/local-transcription-service.md).
