# Codex network approval notes

This file is for the fallback CLI mode only. Read it when the user explicitly asks to use `scripts/image_gen.py` / CLI / API / model controls, or with informed consent for fallback when the built-in tool is unavailable, chroma-key removal fails, or native transparency or a complex cutout is needed.

Network approval details can vary by environment and may become stale. Prefer the defaults in your environment when in doubt.

## Why am I asked to approve image generation calls?
The fallback CLI uses the OpenAI Image API, so it needs outbound network access. Check the active environment for outbound access. Command approval is separate: permission to run a command does not guarantee network access or authorize an API fallback.

## How do I reduce repeated approval prompts?
If you trust the repo and want fewer prompts, use a configuration or profile whose approval policy matches your risk tolerance, or approve a narrowly scoped command prefix when asked.

Example for `config.toml` in the active Codex home (honor `CODEX_HOME`):

```toml
approval_policy = "on-request"
```

If you want quieter automation, you can choose a less interactive approval policy, but do that intentionally and with care.

## Safety note
Reducing approvals lowers friction, but increases risk if you run untrusted code or work in an untrusted repository.
