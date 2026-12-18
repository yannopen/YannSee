# Builds the YannSee installer: viewer + AI module (release), then yannsee-setup.exe, which embeds
# them with the models of models\ (*.ysm), LICENSE and NOTICE.
# Result: target\release\YannSee-setup-<version>.exe
$ErrorActionPreference = "Stop"
Set-Location (Split-Path -Parent $PSScriptRoot)
cargo build --release -p yannsee; if ($LASTEXITCODE) { throw "echec : cargo build --release -p yannsee" }
cargo build --release -p yannsee-upscale; if ($LASTEXITCODE) { throw "echec : cargo build --release -p yannsee-upscale" }
foreach ($m in "general_x4v3.ysm", "anime6b.ysm") {
    if (-not (Test-Path "models\$m")) { throw "models\$m absent (voir tools/convert_esrgan.py)" }
}
cargo build --release -p yannsee-setup; if ($LASTEXITCODE) { throw "echec : cargo build --release -p yannsee-setup" }
$version = (Select-String -Path installer\Cargo.toml -Pattern '^version = "(.*)"').Matches[0].Groups[1].Value
$out = "target\release\YannSee-setup-$version.exe"
Copy-Item target\release\yannsee-setup.exe $out -Force
"{0} : {1:N1} Mo" -f $out, ((Get-Item $out).Length / 1MB)
