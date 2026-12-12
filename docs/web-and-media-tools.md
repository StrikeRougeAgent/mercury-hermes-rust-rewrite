# Use web research, media and voice tools

[Mercury documentation](INDEX.md)

## Purpose

Search the web, read a public page, ask about an image or PDF, generate an image, and speak text, each through the one provider route you configured for it.

## Overview

Mercury advertises five model-facing tools: `web_search`, `web_extract`, `vision_analyze`, `image_generate` and `text_to_speech`. Each tool owns exactly one route. Before a tool is offered to the model, `tools.show` publishes that route's provider, model, capability and entitlement, so a profile never sees a tool it cannot run. A route that is turned off, unconfigured or unentitled answers with that state and `fallback: none`; it never borrows the chat turn's provider or another paid account.

Media results use the same tool-result encoding as an MCP result. The turn stores the bytes as an attachment, the next model request carries them as an image or audio part, and a connected messaging channel delivers them as a native attachment.

## Prerequisites

- A model provider selected under Settings › Accounts, for `vision_analyze`.
- A SearXNG instance with its JSON API enabled, for `web_search`. Set **Search instance** (`web_search_url`) to its base URL.
- A Nous Portal sign-in, for `image_generate`. **Image model** (`image_model`) selects the model; it defaults to the Portal image model Mercury's pets use.
- A provider that serves an OpenAI-compatible `/audio/speech` endpoint, plus **Speech model** (`speech_model`) and **Speech voice** (`speech_voice`), for `text_to_speech`.

`web_tools` offers the two web tools; `media_tools` offers the three media tools. Both are on by default; a tool whose route is unconfigured is still published, but not offered to the model.

## Procedure

1. Ask for research in plain language, or name the tool. `web_search` sends the query to your SearXNG instance and returns each result's title, link and excerpt plus a numbered summary; `web_extract` reads one public `http(s)` page and returns its title, readable text and source link.
2. Attach or name an image or PDF and ask a question. `vision_analyze` takes a public link or a workspace path and sends the file to the selected model as an image or document part, never as text.
3. Ask for a picture. `image_generate` draws one image with the entitled Portal route and returns it as an attachment.
4. Ask for speech, or for a voice note. `text_to_speech` returns the spoken audio as an attachment.
5. Check what is offered and why: `tools.show` lists each web and media tool with its `route`, or `tools.list` shows the `web` and `media` toolsets and their switches.

## Expected result

A web answer quotes the links it used, and the extracted page keeps its source link. An image or PDF question returns the model's answer with the file's MIME type. Generated images and speech arrive as attachments: the saved bytes and MIME type are the provider's, the attachment belongs to the turn that produced it, and a channel that reconnects still delivers it with that turn.

## Failure and recovery

- `disabled` — `web_tools` or `media_tools` is off for this profile; turn it on under Settings › Advanced.
- `unconfigured` — the route has no backend yet. The detail names the setting to fill in: `web_search_url`, `image_model`, or `speech_model`.
- `unentitled` — the route is configured but this profile has no credential for it. Sign in to Nous Portal for images, or select a provider with a key.
- `unsupported` — the selected route cannot serve this capability: the model does not advertise image input, or the provider does not serve an OpenAI-compatible `/audio/speech` endpoint. Select another model or provider.
- A provider refusal keeps the provider's own message (`The speech provider answered HTTP 429: slow down`). Mercury does not retry it on another provider.

`web_extract` refuses a link that resolves to a private or loopback address, and reads HTML and text pages only. `vision_analyze` reads images and PDFs only. A link that redirects is answered with its status instead of being followed, so the transport never re-resolves a host it has not checked.

## Related docs

- [Run your first chat](first-chat.md)
- [Use local voice](native-voice.md)
- [Current limits](limits.md)

## Notes

Video generation is not advertised, and dictation still uses the local recognizer described in [Use local voice](native-voice.md). `image_generate` needs a signed-in Nous Portal account; the free tier does not include it.
