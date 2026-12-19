# Voxtype, with my patches

This is [Voxtype](https://github.com/peteonrails/voxtype), push-to-talk voice-to-text for Linux, with a feature I
wanted for my own desktop. Everything about Voxtype itself is in [its README](../README.md). Please don't report
problems with this fork there.

It's based on the latest Voxtype **release**, now 1.3.2, on the branch `nikarh/v1.3.2`.

| Feature | In short |
|---|---|
| [The `imtype` driver](#the-imtype-driver) | types through a Wayland input method; live dictation shows its guess underlined instead of typing and erasing it |
| [No leading space](#no-leading-space) | live dictation with Parakeet unified no longer starts with a space |

On Arch it's the `voxtype` package in [my pacman repository](https://github.com/nikarh/arch-repo): its ONNX CPU
binaries (`voxtype-onnx-avx2`, `voxtype-onnx-avx512`) are built from this branch, the rest are upstream's releases.

## The `imtype` driver

**Why:** with live typing (Parakeet unified with `streaming = true`), Voxtype types its guess as you speak and corrects
it with backspaces. You see letters appear, vanish and come back, and every correction is a burst of key presses into
the window. An input method can do better: it shows provisional text as a *preedit*, underlined, which the next guess
replaces in place and only the final text is committed.

[imtype](https://github.com/nikarh/imtype) is a small daemon that does this through `zwp_input_method_v2` and falls
back to a virtual keyboard of its own where the field takes no input method. The driver talks to its socket directly
(`$IMTYPE_SOCKET`, or `$XDG_RUNTIME_DIR/imtype-<display>.sock`) and starts it with `imtype status` when nothing answers.
It looks for `imtype` on `PATH` and in `~/.local/bin`.

```toml
[output]
mode = "type"
driver_order = ["imtype", "wtype", "clipboard"]

[parakeet]
model = "parakeet-unified-en-0.6b"
streaming = true
```

- Text goes out as imtype text; Enter, Shift+Enter (`shift_enter_newlines`) and backspaces as imtype keys.
- In a streaming session where `imtype` comes first in `driver_order`, partials are the preedit, finalized segments
  are text (which replaces the preedit), and a revision needs no backspaces. Preedit text is never counted as typed.
- A field without an input method can't show a preedit (imtype answers `via: "nothing"`); for the rest of that
  dictation the partials are typed and corrected with backspaces, as with any other driver.
- Cancelling removes the preedit and backspaces only what was committed. However a dictation ends, no preedit is
  left behind.

**How:** the preedit isn't tied to imtype. The output driver trait (`TextOutput` in `src/output/mod.rs`) has
`preedit()`, which returns a `Preedit` handle when the driver can show one (`set_preedit`, `clear_preedit`, `commit`,
`backspaces`), and `supports_preedit()`. By default a driver has none, so wtype, dotool, ydotool, the clipboard and
the rest are as upstream. The streaming session (`src/output/streaming.rs`) asks the first driver in the chain for
its handle and only uses that interface: with one, partials are its preedit; without one, or once `set_preedit`
says the field can't show it, partials are typed and backspaced. The session keeps the handle so it can still commit
or remove the preedit after the chain is gone, and `output::clear_preedit()` removes one a dictation left behind.
Another typing tool that learns preedit only has to implement `Preedit` and return it from `preedit()`.

## No leading space

**Why:** Parakeet unified decodes SentencePiece pieces, which start every word with a space, the first word of a
dictation included. Only the final text was trimmed, so with live typing every dictation began with a space. Now the
streaming session drops leading whitespace from whatever comes first in a dictation (typed, shown as a preedit or
committed); later pieces keep their separating space.
