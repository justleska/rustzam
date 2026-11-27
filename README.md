# Rustzam — Music Recognition

Rustzam is a desktop music-recognition application written in Rust. It identifies songs by comparing an audio recording against a local library of WAV files using audio fingerprints.

Rustzam runs locally and uses your own reference music library. The Windows executable published in **GitHub Releases** is a prebuilt application: users do not need to install Python, Rust, Cargo, or the Rust dependencies.

## Features

- **Microphone recognition** — record from your default microphone and search for a matching song.
- **WAV file recognition** — select an existing WAV recording to identify it.
- **Audio fingerprinting** — extract spectrogram peaks and generate hashes to match recordings.
- **Live visualizations** — view the waveform, volume level, and frequency spectrum while recording.
- **Match details** — display the identified track, match score, confidence level, and technical information.
- **Local database** — build, save, load, and refresh a fingerprint database from your own WAV collection.

## Download and run (Windows)

1. Open this repository's **Releases** page.
2. Download `Rustzam-Windows-x64.exe` from the latest release.
3. Put the executable in a folder where you have permission to create files.
4. Create a folder named `songs` beside the executable and put your reference `.wav` files in it.
5. Run `Rustzam-Windows-x64.exe`.

On first launch, Rustzam scans the `songs` folder and creates `rustzam_db.bin`. Add your WAV files **before** the first launch so the initial database includes them. If you add or remove songs later, use **Refresh Database** in the application.

### Keep the app's data together

Rustzam currently looks for `songs/` and stores `rustzam_db.bin` in its **working directory**. To make sure it uses the folder containing the executable, open PowerShell in that folder and launch it like this:

```powershell
.\Rustzam-Windows-x64.exe
```

Keep the `songs` folder beside the executable. The database is generated automatically; you do not need to download or create it yourself. Your WAV collection and generated database are separate from the executable and should not be committed to the source repository.

### What you need

- 64-bit Windows on an Intel or AMD processor (Windows x64).
- A microphone for microphone recognition. WAV file recognition does not require a microphone.
- Your own reference WAV files in `songs/`.

No Python installation, Cargo, or Rust toolchain is required to run the prebuilt Windows release.

## Build from source

### Requirements

- A recent stable Rust toolchain.
- On Windows, the **MSVC** Rust toolchain and Microsoft C++ Build Tools, including the *Desktop development with C++* workload and a Windows SDK.

### Build on Windows (x64)

From the repository directory, run:

```powershell
rustup default stable-x86_64-pc-windows-msvc
rustup target add x86_64-pc-windows-msvc
$env:RUSTFLAGS = "-C target-feature=+crt-static"
cargo test --release --target x86_64-pc-windows-msvc
cargo build --release --target x86_64-pc-windows-msvc
```

The executable is created at:

```text
target/x86_64-pc-windows-msvc/release/rustzam.exe
```

To copy it to a clearly named release asset:

```powershell
Copy-Item ".\target\x86_64-pc-windows-msvc\release\rustzam.exe" ".\Rustzam-Windows-x64.exe"
```

The `crt-static` setting statically links the Microsoft C runtime to make the executable easier to run on other compatible Windows x64 machines. It does not make the application cross-platform or remove its dependency on Windows system components.

You can also build and run the application on your current host with:

```sh
cargo run --release
```

## Publish the executable on GitHub Releases

You can upload an executable built on your own PC. You do **not** have to compile it on GitHub or commit the `.exe` to the repository.

1. Build the Windows x64 executable using the commands above.
2. Open the repository on GitHub and select **Releases**.
3. Select **Draft a new release**, choose a version tag such as `v0.1.0`, and add release notes.
4. Attach `Rustzam-Windows-x64.exe` (or rename `rustzam.exe` to that filename) under the release assets.
5. Publish the release.

The GitHub Actions workflow in `.github/workflows/release.yml` can also build and publish the same single Windows x64 `.exe` automatically when you push a version tag (`v*`). It runs the tests, builds the executable, and attaches it to the GitHub Release. You can use this workflow instead of uploading a local build manually.

## Supported audio

- The song-library scanner reads `.wav` files from `songs/`.
- The WAV file picker accepts `.wav` and `.wave` files.
- WAV decoding supports PCM 8-bit, 16-bit, 24-bit, and 32-bit audio, as well as IEEE float 32-bit and 64-bit audio.
- For multi-channel WAV files, Rustzam uses the first channel.
- Microphone input is captured from the system's default input device, converted to mono, and resampled to 44.1 kHz for fingerprinting.

## Technical details

The Rust implementation keeps the original fingerprinting approach and parameters:

| Setting | Value |
| --- | ---: |
| FFT size (`NFFT`) | 4096 samples |
| Hop size | 2048 samples (50% overlap) |
| Peak threshold | 80th percentile |
| Local-maximum neighbourhood | 20 × 20 |
| Fan-out | 10 peaks |
| Hash | SHA-1 of `freq1|freq2|delta` |

The FFT, SHA-1 implementation, WAV decoding, peak-neighbourhood filtering, fingerprint matching, and database serialization are implemented in the project. The three direct Rust dependencies are:

- [`eframe`](https://crates.io/crates/eframe) — desktop GUI (egui).
- [`cpal`](https://crates.io/crates/cpal) — microphone/audio input.
- [`rfd`](https://crates.io/crates/rfd) — native file picker.

## Database and compatibility

Rustzam saves its local database as `rustzam_db.bin` in the working directory. This is a Rust-specific binary format and is not compatible with legacy Python pickle databases. Rustzam builds its own database from the WAV files in `songs/`. Keep the original WAV files: they are the source used to rebuild the database.

## Platform support

The prebuilt release asset is for **Windows x64 (Intel/AMD, 64-bit)**. It is not a universal executable: Windows ARM64, macOS, and Linux require separate builds for their respective targets.

## Contributing

Contributions are welcome. You can fork the repository, create a feature branch, commit your changes, and open a pull request. Please include relevant test coverage when changing the fingerprinting or database code.
