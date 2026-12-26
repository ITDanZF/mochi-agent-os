# Custom Sticker & Expression Pack (Optional)

Mochi Agent OS includes a `<40ms` native Rust sticker/meme compositor (`yuzu-channel-wechat/src/meme.rs`).

- **Zero-asset default**: If this folder has no images, the compositor automatically renders clean minimalist cream rounded cards with mood badges (`MOCHI_OS` cyber status HUD or mood pills) and bold stroke-outlined CJK captions.
- **Custom character pack**: Drop your own square/portrait character images here using these filenames to enable full-bleed illustrated sticker generation:
  - `expr-01-happy.jpg` — Happy / greeting
  - `expr-02-shock.jpg` — Surprised / blushing / overheat
  - `expr-03-exhausted.jpg` — Tired / low battery / debugging smoke
  - `expr-04-smug.jpg` — Confident / playful tease
  - `expr-05-typing.jpg` — Working / coding / analyzing
  - `expr-06-cta.jpg` — Thank you / cheering / heart
- You may also place a fallback `../avatar.png` (at `assets/avatar.png`).
