# Build & Test

```powershell
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
$env:CARGO_TARGET_DIR = "$env:LOCALAPPDATA\Temp\bluefeather-target"
cargo test --all-targets
```
