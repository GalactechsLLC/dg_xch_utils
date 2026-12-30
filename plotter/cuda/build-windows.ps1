# Builds the Windows x64 CUDA plotting helpers that dgx.exe carries:
#   <Out>\gh3\dgx-c29-cuda.exe ... dgx-c33-cuda.exe    Gigahorse 3, with nvcc and MSVC
#   <Out>\pos2\dg_xch_plotter_cuda.exe and -sm_XX.exe  PoS2, with cuda-oxide and MSVC
# The Linux release container cross-compiles dgx.exe and cannot run these toolchains, so the
# helpers are built here and handed to it:
#   WINDOWS_CUDA=<Out> docker/build-release.sh windows
#
# Needs Visual Studio 2022 C++ build tools, CUDA Toolkit 13.0 or newer (CUDA_PATH), and for
# PoS2 the cuda-oxide Windows setup: libclang (LIBCLANG_PATH), vcpkg libffi (VCPKG_ROOT) and
# cargo-oxide. See plotter/cuda/README.md.
#
#   powershell -ExecutionPolicy Bypass -File plotter\cuda\build-windows.ps1 -Out D:\out
param(
    [Parameter(Mandatory = $true)][string]$Out,
    [string]$Arches = "sm_86 sm_120",
    [switch]$SkipGh3,
    [switch]$SkipPos2
)
$ErrorActionPreference = "Stop"
if (-not $env:CUDA_PATH) { throw "Set CUDA_PATH to a CUDA Toolkit 13.0 or newer" }
$nvcc = Join-Path $env:CUDA_PATH "bin\nvcc.exe"
if (-not (Test-Path $nvcc)) { throw "nvcc.exe was not found under $env:CUDA_PATH" }

# Load the MSVC x64 environment into this session.
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$install = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (-not $install) { throw "Visual Studio C++ build tools were not found" }
$vcvars = Join-Path $install "VC\Auxiliary\Build\vcvars64.bat"
cmd /c "`"$vcvars`" >NUL && set" | ForEach-Object {
    if ($_ -match "^([^=]+)=(.*)$") { Set-Item "env:$($Matches[1])" $Matches[2] }
}
$env:CUDA_TOOLKIT_PATH = $env:CUDA_PATH
$env:PATH = "$env:CUDA_PATH\bin\x64;$env:CUDA_PATH\bin;$env:PATH"

New-Item -ItemType Directory -Force $Out | Out-Null
$Out = (Resolve-Path $Out).Path

if (-not $SkipGh3) {
    $gh3 = Join-Path $Out "gh3"
    New-Item -ItemType Directory -Force $gh3 | Out-Null
    $source = Join-Path $PSScriptRoot "c30_plot.cu"
    # Native sm_120 code lets a 50-series card run without JIT-compiling newer PTX.
    $gencode = '"-gencode=arch=compute_86,code=[sm_86,compute_86]"'
    $archs = cmd /c "`"$nvcc`" --list-gpu-code"
    if ($archs -contains "sm_120") { $gencode += ' -gencode=arch=compute_120,code=sm_120' }
    # CUDA 13 keeps the CUB headers under include\cccl.
    $include = ""
    $cccl = Join-Path $env:CUDA_PATH "include\cccl"
    if (Test-Path $cccl) { $include = "-I `"$cccl`"" }
    foreach ($level in 29..33) {
        $exe = Join-Path $gh3 "dgx-c$level-cuda.exe"
        # /MT links the C++ runtime statically: no Visual C++ redistributable is needed.
        cmd /c "`"$nvcc`" -O3 -std=c++17 -Xcompiler /EHsc,/MT,/bigobj $gencode $include -DDGX_GH_LEVEL=$level `"$source`" -o `"$exe`""
        if ($LASTEXITCODE -ne 0) { throw "C$level CUDA helper failed to compile" }
        Remove-Item (Join-Path $gh3 "dgx-c$level-cuda.exp"), (Join-Path $gh3 "dgx-c$level-cuda.lib") -ErrorAction SilentlyContinue
        "built $exe"
    }
}

if (-not $SkipPos2) {
    $pos2 = Join-Path $Out "pos2"
    New-Item -ItemType Directory -Force $pos2 | Out-Null
    # Match the static C++ runtime of the CUB library (/MT in build.rs).
    $env:RUSTFLAGS = "-C target-feature=+crt-static"
    $target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $PSScriptRoot "target" }
    Push-Location $PSScriptRoot
    try {
        $first = $true
        foreach ($arch in $Arches.Split(" ", [StringSplitOptions]::RemoveEmptyEntries)) {
            cmd /c "cargo oxide build --arch $arch --materialize-cubin -- --locked --release"
            if ($LASTEXITCODE -ne 0) { throw "PoS2 CUDA helper failed to build for $arch" }
            # The first architecture is the launcher; it starts the sibling that matches a GPU.
            $name = if ($first) { "dg_xch_plotter_cuda.exe" } else { "dg_xch_plotter_cuda-$arch.exe" }
            $first = $false
            Copy-Item (Join-Path $target "release\dg_xch_plotter_cuda.exe") (Join-Path $pos2 $name) -Force
            "built $(Join-Path $pos2 $name)"
        }
    } finally { Pop-Location }
}
