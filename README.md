# Spout

Spout is a command-line tool for uploading videos to YouTube. The default workflow uses YouTube Studio to set metadata, thumbnails, ads, visibility, and publication schedules.

## Quick start

1. Download the `full` archive for your platform and extract it. [GitHub Releases](https://github.com/arcana-flow/spout/releases)
2. Sign in to YouTube Studio in Chrome or Chromium and enable local remote debugging. [Browser setup](docs/youtube-studio.md#youtube-studio-route-setup-default)
3. Run the following from the extracted directory, replacing `UC...` with your channel ID.

   ```sh
   ./spout upload clip.mp4 --channel UC... --visibility private
   ```

   On Windows PowerShell, use `.\spout.exe` in place of `./spout`.

## Portable Releases

Extract the archive and run `spout` (or `spout.exe`) directly. Keep the archive contents together. Spout can run from any working directory.

- **`full`** includes the Studio bridge, Python, and its dependencies.
- **`slim`** includes the executable and `bridge/`. To use Studio, install the locked dependencies into an external Python 3.12 environment and select its Python with `SPOUT_STUDIO_PYTHON` or put it on `PATH`.

Windows x64, Linux x64, macOS Intel, and macOS Apple Silicon each have both variants.

## Documentation

| Guide | Covers |
| --- | --- |
| [YouTube Studio uploads](docs/youtube-studio.md) | Browser setup, upload options, scheduling, and optional models |
| [Jobs and recovery](docs/jobs.md) | Background uploads, job status, retries, and local state |
| [YouTube Data API uploads](docs/youtube-api.md) | Explicit API route, OAuth, and Content ID configuration |
| [Building and developing Spout](docs/development.md) | Source builds, project layout, and architecture decisions |
