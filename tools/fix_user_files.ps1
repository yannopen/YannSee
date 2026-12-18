# Puts YannSee's per-user files in place for real (run from the user's own terminal, outside
# Claude's sandbox) and checks the file association in the registry.
# Copies only; never overwrites or deletes an existing file.
$ErrorActionPreference = "Continue"
$dst = Join-Path $env:APPDATA "YannSee"
$models = Join-Path $dst "models"
New-Item -ItemType Directory -Force $models | Out-Null

"== Modeles IA"
foreach ($m in "general_x4v3.ysm", "anime6b.ysm") {
    $target = Join-Path $models $m
    if (Test-Path $target) { "  $m : deja present" }
    else { Copy-Item (Join-Path "C:\proj\YannSee\models" $m) $target; "  $m : copie ($((Get-Item $target).Length) octets)" }
}

"== Panier et reglages"
foreach ($f in "basket.txt", "config.toml") {
    $target = Join-Path $dst $f
    $src = Join-Path "C:\proj\YannSee\target\release" $f
    if (Test-Path $target) { "  $f : deja dans APPDATA (non touche)" }
    elseif (Test-Path $src) { Copy-Item $src $target; "  $f : copie depuis target\release" }
    else { "  $f : aucun original" }
}
Get-ChildItem $dst -Recurse -File | ForEach-Object { "  $($_.FullName)  $($_.Length) octets" }

"== Association des fichiers (registre)"
foreach ($k in "HKCU:\Software\Classes\YannSee.Image\shell\open\command", "HKCU:\Software\Classes\Applications\yannsee.exe\shell\open\command") {
    if (Test-Path $k) { "  $k`n    $((Get-ItemProperty $k).'(default)')" } else { "  $k : ABSENT" }
}
foreach ($e in ".cbr", ".cbz", ".jpg") {
    $p = "HKCU:\Software\Classes\$e\OpenWithProgids"
    $has = (Test-Path $p) -and ((Get-ItemProperty $p).PSObject.Properties.Name -contains "YannSee.Image")
    "  $e propose YannSee : $has"
}
