# lvim-player

Sound and video in the terminal, for the previews of the lvim tools:
[lvim-fuzzy-commander](https://github.com/lvim-tech/lvim-fuzzy-commander) (the file manager, `lvc`) and
[lvim-fuzzy](https://github.com/lvim-tech/lvim-fuzzy-cli) (the finder, `lfz`). It is a library they share
(the player, and the view they draw it with), and a small program of its own, `lvim-player FILE`.

- **Sound**: decoded with [symphonia](https://github.com/pdeljanov/Symphonia) (MP3, FLAC, WAV, OGG Vorbis,
  AAC / M4A, …), anything else through `ffmpeg`; played with [cpal](https://github.com/RustAudio/cpal) on
  PipeWire (ALSA where there is no PipeWire). The sound is the clock: the picture follows what is heard.
- **Video**: frames from `ffmpeg`, at the size they are shown (never larger than the video itself: the terminal
  scales up for free), up to 60 a second; a frame that comes late is dropped, never queued. Rotation and the
  pixel shape are taken from the file. A video with no sound gets a silent clock.
- **The picture**: the kitty graphics protocol (kitty, Ghostty, WezTerm; through Zellij too, by its Unicode
  placeholders), else half blocks.
- **The bar**: ▶ / ‖ / ■, the played line (a picture of its own, so it moves smoothly), the time and the volume,
  in the colours of the tool's theme.
- **The whole screen** (`f`): the video in a window of its own at the screen's quality. [mpv](https://mpv.io) is
  the engine (it decodes on the graphics card) and nothing more: it runs with no config, no scripts of its own,
  no on-screen controller and no key bindings. It is driven over its IPC socket, and the bar over the picture
  and the keys are ours, the same as in the terminal; the bar shows on a key or when the mouse moves, a click
  or a drag on its line goes to that place. `f`, `q` or `Esc` (or closing the window) comes back to the
  terminal where the window was.

## Keys

The same in every tool; the letters work in the Bulgarian phonetic layout too.

| Key | |
|---|---|
| `space`, `p` | play / pause |
| `h` / `l`, `←` / `→` | back / on 5 s |
| `H` / `L` | back / on 30 s |
| `j` / `k`, `↓` / `↑`, `-` / `+` | quieter / louder |
| `0` | from the start |
| `f` | the whole screen (a video) |
| `x` | stop |
| `Esc` | close (`q` too) |

In **lvc**: `v p` (or the leader then `M`) plays the file under the cursor in the preview; `v f` opens it in the
player, paused on the first picture. In **lfz**: `ctrl-]` on a sound or a video goes into its player (on a text
file it still focuses Neovim). While the player is open, its keys are the button bar.

## In Neovim

The repository is a Neovim plugin too (`lua/lvim-player`): the player over a window, for
[lvim-commander](https://github.com/lvim-tech/lvim-commander) (`vp` plays the file under the cursor over the quick
view, `vf` opens a sound or a video in the player, paused) and [lvim-picker](https://github.com/lvim-tech/lvim-fuzzy-picker)
(`<C-]>` on a sound or a video in the preview). Neovim does not hand its terminal over, so `lvim-player --serve` plays the
file and writes the pictures to the terminal's device itself, as [lvim-image](https://github.com/lvim-tech/lvim-image)
does; a float over the window lays the cells they show in, and the bar. The float has the focus and the keys above;
`q` / `Esc` close it. Pictures need kitty's Unicode placeholders (lvim-image's detection); elsewhere it plays the sound,
with the bar in cells, and `f` still opens the whole screen.

```lua
require("lvim-player").open({ win = vim.api.nvim_get_current_win(), path = "clip.mp4", paused = false })
```

## The program

```
lvim-player FILE [--fps N] [--half] [--no-video]
lvim-player --serve        # for Neovim: JSON lines on stdin (src/serve.rs)
```

- `--fps N`: at most N pictures a second (60; the video's own rate is the cap below that);
- `--half`: half blocks even where the terminal has kitty graphics;
- `--no-video`: only the sound.

## Needs

- `ffmpeg` and `ffprobe` for video (and for the sound formats symphonia does not read);
- `mpv` for the whole screen (only for `f`);
- PipeWire or ALSA (`libasound` to build).

## The library

- `Player` — open a file, `play` / `pause` / `seek_to` / `set_volume`, its `state` (where, how long, paused, ended)
  and the video frame due now (`frame`);
- `view::View` — what a tool needs: `start` a file in an area, `act` on a key (`view::act_for`), `tick` (the bytes
  of the next frame for the terminal), `draw_picture` and `draw_status` on the tool's canvas, `keys` for its
  button bar, `wake_in` for its main loop;
- `fullscreen::Fullscreen` — the whole-screen window (mpv over IPC, our bar and keys).

The lvim tools depend on it by its git URL; local checkouts are patched in by `../.cargo/config.toml`.

## License

BSD-3-Clause
