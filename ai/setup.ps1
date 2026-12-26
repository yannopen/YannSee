# YannSee: installs what the "AI redraw" menu needs into one folder (started by src/reimagine.rs).
#
#   powershell -ExecutionPolicy Bypass -File setup.ps1 -Folder <folder> [-ModelsOnly] [-Need vae,controlnet,checkpoints]
#
# <folder>\uv\        uv (gets Python and the packages; nothing is installed system-wide)
# <folder>\python\    Python 3.12
# <folder>\ComfyUI\   ComfyUI, used as a library
# <folder>\venv\      PyTorch (CUDA) and packages
# <folder>\ComfyUI\models\...   models
# -ModelsOnly: a working ComfyUI is already there, only add models.
# -Need: which models to download; YannSee checks what the folder already has.
# Each step is skipped when already done, and downloads resume: run it again after a failure.
# Output: tab-separated lines "progress <0-1> <text>", "done", "error <message>".
param(
    [Parameter(Mandatory)][string]$Folder,
    [switch]$ModelsOnly,
    [string]$Need = "vae,controlnet,checkpoints"
)
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false

$UvVersion = "0.14.0"
$ComfyVersion = "0.44.0"
$TorchIndex = "https://download.pytorch.org/whl/cu130"
$Torch = @("torch==2.14.1", "torchvision", "torchaudio")

$comfy = if (Test-Path (Join-Path $Folder "main.py")) { $Folder } else { Join-Path $Folder "ComfyUI" }
$models = Join-Path $comfy "models"
$files = @(
    @{ dir = "vae"; name = "sdxl_vae_fp16_fix.safetensors"
        url = "https://huggingface.co/madebyollin/sdxl-vae-fp16-fix/resolve/main/sdxl_vae.safetensors"
        size = 334641162; sha = "235745af8d86bf4a4c1b5b4f529868b37019a10f7c0b2e79ad0abca3a22bc6e1" },
    @{ dir = "controlnet"; name = "controlnet-union-sdxl-1.0-promax.safetensors"
        url = "https://huggingface.co/xinsir/controlnet-union-sdxl-1.0/resolve/main/diffusion_pytorch_model_promax.safetensors"
        size = 2513342408; sha = "9fae2e50cb431bfcbe05822b59ec2228df545ef27f711dea8949e9f4ed9f7cdc" },
    @{ dir = "checkpoints"; name = "RealVisXL_V5.0_fp16.safetensors"
        url = "https://huggingface.co/SG161222/RealVisXL_V5.0/resolve/main/RealVisXL_V5.0_fp16.safetensors"
        size = 6938065488; sha = "6a35a7855770ae9820a3c931d4964c3817b6d9e3c6f9c4dabb5b3a94e5643b80" }
)

function Say([double]$value, [string]$text) {
    $v = $value.ToString("0.000", [Globalization.CultureInfo]::InvariantCulture)
    [Console]::Out.WriteLine("progress`t$v`t$text")
    [Console]::Out.Flush()
}

# Runs a program, its output going to a log file; $tick is called twice a second.
function Run([string]$exe, [string[]]$arguments, [scriptblock]$tick) {
    $quoted = $arguments | ForEach-Object { if ($_ -match '\s') { '"' + $_ + '"' } else { $_ } }
    $log = Join-Path $PSScriptRoot "install.log"
    $p = Start-Process $exe -ArgumentList $quoted -NoNewWindow -PassThru -RedirectStandardError $log -RedirectStandardOutput "$log.out"
    $null = $p.Handle  # keeps ExitCode readable
    while (-not $p.WaitForExit(500)) { if ($tick) { & $tick } }
    if ($p.ExitCode) {
        $tail = (Get-Content $log -Tail 3 -ErrorAction SilentlyContinue) -join " "
        throw "$([IO.Path]::GetFileName($exe)) : code $($p.ExitCode). $tail"
    }
}

function Download([string]$url, [string]$dest, [long]$size, [string]$sha, [double]$from, [double]$to, [string]$label) {
    if (Test-Path $dest) { return }
    New-Item -ItemType Directory -Force (Split-Path $dest) | Out-Null
    $part = "$dest.part"
    $curl = Join-Path $env:SystemRoot "System32\curl.exe"
    if (-not (Test-Path $part) -or (Get-Item $part).Length -ne $size -or $size -eq 0) {
        $tick = {
            if (Test-Path $part) {
                $n = (Get-Item $part).Length
                $share = if ($size) { [Math]::Min(1, $n / $size) } else { 0 }
                $of = if ($size) { " / {0:N1} Go" -f ($size / 1e9) } else { "" }
                Say ($from + ($to - $from) * $share) ("{0} : {1:N1}{2}" -f $label, ($n / 1e9), $of)
            }
        }.GetNewClosure()
        Say $from $label
        Run $curl @("-L", "--fail", "-sS", "--retry", "5", "--retry-delay", "3", "-C", "-", "-o", $part, $url) $tick
    }
    if ($sha) {
        Say $to "Vérification de $label"
        if ((Get-FileHash $part -Algorithm SHA256).Hash -ne $sha) {
            Remove-Item $part
            throw "$label : fichier endommagé, relancez l'installation"
        }
    }
    Move-Item $part $dest
}

try {
    New-Item -ItemType Directory -Force $Folder | Out-Null
    $at = 0.0
    if (-not $ModelsOnly) {
        if (-not (Get-Command nvidia-smi -ErrorAction SilentlyContinue)) {
            throw "carte graphique NVIDIA (ou son pilote) introuvable"
        }
        $uv = Join-Path $Folder "uv\uv.exe"
        if (-not (Test-Path $uv)) {
            $zip = Join-Path $Folder "uv.zip"
            Download "https://github.com/astral-sh/uv/releases/download/$UvVersion/uv-x86_64-pc-windows-msvc.zip" $zip 0 "" 0.0 0.01 "uv"
            Expand-Archive $zip (Join-Path $Folder "uv") -Force
            Remove-Item $zip
        }
        if (-not (Test-Path (Join-Path $comfy "main.py"))) {
            $zip = Join-Path $Folder "comfyui.zip"
            Download "https://github.com/Comfy-Org/ComfyUI/archive/refs/tags/v$ComfyVersion.zip" $zip 0 "" 0.01 0.02 "ComfyUI"
            Say 0.02 "Installation de ComfyUI"
            $tmp = Join-Path $Folder "comfyui.tmp"
            Expand-Archive $zip $tmp -Force
            Copy-Item (Join-Path $tmp "ComfyUI-$ComfyVersion") $comfy -Recurse -Force
            Remove-Item $tmp -Recurse -Force
            Remove-Item $zip
        }
        $env:UV_PYTHON_INSTALL_DIR = Join-Path $Folder "python"
        $env:UV_CACHE_DIR = Join-Path $Folder "cache"
        $env:UV_LINK_MODE = "hardlink"
        $venv = Join-Path $Folder "venv"
        $python = Join-Path $venv "Scripts\python.exe"
        $ready = Join-Path $venv "yannsee-ready.txt"
        if (-not (Test-Path $ready)) {
            if (-not (Test-Path $python)) {
                Say 0.03 "Installation de Python"
                Run $uv @("venv", "--python", "3.12", "--managed-python", $venv)
            }
            Say 0.05 "Installation de PyTorch (environ 3 Go)"
            Run $uv (@("pip", "install", "--python", $python, "--index-url", $TorchIndex) + $Torch)
            Say 0.2 "Installation des bibliothèques"
            Run $uv @("pip", "install", "--python", $python, "-r", (Join-Path $comfy "requirements.txt"))
            Say 0.24 "Vérification de PyTorch"
            Run $python @("-c", "import torch,sys;sys.exit(0 if torch.cuda.is_available() else 3)")
            Set-Content $ready "ok"
            Remove-Item $env:UV_CACHE_DIR -Recurse -Force -ErrorAction SilentlyContinue
        }
        $at = 0.25
    }
    $wanted = $Need.Split(',')
    $todo = @($files | Where-Object { $wanted -contains $_.dir })
    $total = ($todo | ForEach-Object { $_.size } | Measure-Object -Sum).Sum
    foreach ($f in $todo) {
        $next = $at + (1 - $at) * ($f.size / $total)
        if ($f -eq $todo[-1]) { $next = 1.0 }
        Download $f.url (Join-Path (Join-Path $models $f.dir) $f.name) $f.size $f.sha $at $next $f.name
        $total -= $f.size
        $at = $next
    }
    [Console]::Out.WriteLine("done")
}
catch {
    $m = ("$_" -replace '[\r\n\t]+', ' ')
    [Console]::Out.WriteLine("error`t$m")
    exit 1
}
