# Latest model guide

This file is a fallback, not an API availability guarantee or a KD4 default.
Verify recommendations in the [current model guide](https://developers.openai.com/api/docs/guides/latest-model),
[model catalog](https://developers.openai.com/api/docs/models), and [deprecations](https://developers.openai.com/api/docs/deprecations)
before repeating them.

## Current model map

| Model ID | Use for |
| --- | --- |
| `gpt-6.3-astra` | Flagship for demanding reasoning and coding |
| `gpt-6.2-astra` | Earlier Astra; preserve explicitly selected targets |
| `gpt-6.2-sol` | Complex coding and agent workflows at lower cost than Astra |
| `gpt-6.1-terra` | Efficient visual reasoning and computer use; supports `reasoning.effort: none` |
| `gpt-6-luna` | Cost-sensitive, high-volume tasks; supports `reasoning.effort: none` |
| `gpt-5.5`, `gpt-5.5-pro`, `gpt-5.4` | Earlier model families; preserve explicitly selected targets unless migration is requested |
| `gpt-5.4-mini` | Lower-cost testing and lighter production workflows |
| `gpt-5.4-nano` | High-throughput simple tasks and classification |
| `gpt-5.3-codex` | Earlier coding-specific model; verify availability for an existing integration |
| `gpt-image-2.6-sunburst` | Detailed image generation and edits |
| `gpt-image-2.6-flare` | Image generation and edits for fast iteration |
| `gpt-image-2` | Earlier image generation and editing model |
| `gpt-image-1.5` | Less expensive image generation and edit quality |
| `gpt-image-1-mini` | Cost-optimized image generation |
| `gpt-4o-mini-tts` | Text-to-speech |
| `gpt-transcribe` | Speech-to-text for file and Realtime input |
| `gpt-4o-mini-transcribe` | Earlier lower-cost speech-to-text option |
| `gpt-live-1.1` | Full-duplex multilingual voice |
| `gpt-realtime-2.1` | Realtime reasoning with tool use |
| `gpt-realtime-2.1-mini` | Smaller Realtime reasoning model with tool use |
| `gpt-audio` | Chat Completions audio input and output |
| `gpt-audio-mini` | Cheaper Chat Completions audio workflows |
| `omni-moderation-latest` | Text and image moderation |
| `text-embedding-3-large` | Higher-quality retrieval embeddings; default in this skill because no best-specific row exists |
| `text-embedding-3-small` | Lower-cost embeddings |

The Videos API, including `sora-2` and `sora-2-pro`, has been shut down;
the deprecations page lists no one-to-one replacement.

## Maintenance notes

- This file will drift unless it is periodically re-verified against current OpenAI docs.
- If this file conflicts with current docs, the docs win.
