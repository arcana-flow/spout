# Spout

Spout is a command-line tool for uploading videos to YouTube. The default workflow uses YouTube Studio to set metadata, thumbnails, ads, visibility, and publication schedules.

## Quick start

1. Download the `slim` archive for your platform and extract it. [GitHub Releases](https://github.com/arcana-flow/spout/releases)
2. Set up Python 3.12 and the Studio bridge dependencies. Sign in to YouTube Studio in Chrome or Chromium and enable local remote debugging. [Studio setup](docs/youtube-studio.md#youtube-studio-route-setup-default)
3. Run the following from the extracted directory, replacing `UC...` with your channel ID.

   ```sh
   ./spout upload clip.mp4 --channel UC... --visibility private
   ```

   On Windows PowerShell, use `.\spout.exe` in place of `./spout`.

## Bilibili chapters

For Bilibili Web submissions, pass `--chapters-file` with a UTF-8 timeline such as:

```text
00:00 开场
02:30 正文
06:15 总结
```

Start at `00:00` and list each chapter in increasing time order. Use `MM:SS` or `HH:MM:SS`. Bilibili supports up to 10 chapters, titles up to 16 characters as counted by its web editor, and chapters at least 5 seconds long in videos at least 60 seconds long. Put `ffprobe` on `PATH` so Spout can determine the video's duration for the last chapter.

```sh
spout upload clip.mp4 --platform bilibili --tid 17 --tag demo --chapters-file chapters.txt
```

Rust callers can use `bilibili::validate_chapter_timeline` to check a timeline without probing the video. Use `bilibili::parse_chapter_timeline` for text or `BilibiliChapters::new` for explicit intervals, passing the video duration in whole seconds in either case, then assign the result to `BilibiliSubmit::chapters` as `Some(chapters)`.

## Portable Releases

Extract the archive and run `spout` (or `spout.exe`) directly. Keep the archive contents together. Spout can run from any working directory.

Windows x64, Linux x64, macOS Intel, and macOS Apple Silicon each have one `slim` archive containing the executable and `bridge/`. To use Studio, install the locked dependencies into a Python 3.12 environment and select its Python with `SPOUT_STUDIO_PYTHON` or put it on `PATH`.

## Documentation

| Guide | Covers |
| --- | --- |
| [YouTube Studio uploads](docs/youtube-studio.md) | Browser setup, upload options, scheduling, and optional models |
| [Jobs and recovery](docs/jobs.md) | Background uploads, job status, retries, and local state |
| [YouTube Data API uploads](docs/youtube-api.md) | Explicit API route, OAuth, and Content ID configuration |
| [Using Spout from Rust](docs/rust-library.md) | Cargo dependencies, blocking uploads, checkpoints, and Studio status |
| [Building and developing Spout](docs/development.md) | Source builds, project layout, and architecture decisions |
