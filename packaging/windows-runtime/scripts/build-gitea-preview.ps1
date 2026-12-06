[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BuildRoot,
    [Parameter(Mandatory)][uri]$ServerUrl,
    [Parameter(Mandatory)][ValidatePattern('^reims-go/reims-vgpu$')][string]$Repository,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{40}$')][string]$RuntimeCommit,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{40}$')][string]$PackagingCommit
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

function Get-PathBelow([string]$Root, [string]$RelativePath) {
    if (-not $Root) { throw "Missing runner toolchain path for $RelativePath" }
    $path = Join-Path $Root $RelativePath
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing runner tool: $path" }
    return $path
}

function Checkout-Commit([string]$Directory, [string]$Url, [string]$Commit) {
    git init --quiet $Directory
    git -C $Directory config --local core.autocrlf false
    git -C $Directory remote add origin $Url
    git -C $Directory fetch --quiet --depth=1 origin $Commit
    git -C $Directory checkout --quiet --detach FETCH_HEAD
    if ((git -C $Directory rev-parse HEAD) -cne $Commit) {
        throw "Unexpected checkout commit for $Url"
    }
}

if ($ServerUrl.Scheme -ne 'https' -or $ServerUrl.UserInfo) {
    throw 'The preview build requires the HTTPS URL of the Gitea instance'
}
if (-not $env:REIMS_RUNTIME_RUSTUP_HOME -or
    -not (Test-Path -LiteralPath $env:REIMS_RUNTIME_RUSTUP_HOME -PathType Container)) {
    throw 'REIMS_RUNTIME_RUSTUP_HOME must point to the runner Rustup toolchains'
}

$msys2 = $env:REIMS_RUNTIME_MSYS2
$bash = Get-PathBelow $msys2 'usr/bin/bash.exe'
$zstd = Get-PathBelow $msys2 'usr/bin/zstd.exe'
$null = Get-PathBelow $msys2 'clang64/bin/clang.exe'
$null = Get-PathBelow $env:REIMS_RUNTIME_RUSTUP_BIN 'rustup.exe'
$null = Get-PathBelow $env:REIMS_RUNTIME_RUSTUP_BIN 'cargo.exe'
$server = $ServerUrl.AbsoluteUri.TrimEnd('/')
$runtimeRepo = Join-Path $BuildRoot 'runtime'
$utilRepo = Join-Path $BuildRoot 'reims-util'
$metalRepo = Join-Path $BuildRoot 'metal2vulkan'
$cargoHome = Join-Path $BuildRoot 'cargo'
$dataHome = Join-Path $BuildRoot 'data'
$cacheHome = Join-Path $BuildRoot 'cache'
$outDir = Join-Path $BuildRoot 'releases'

$env:PATH = "$env:REIMS_RUNTIME_RUSTUP_BIN;$env:PATH"
$env:CARGO_HOME = $cargoHome
$env:CARGO_INSTALL_ROOT = $cargoHome
$env:RUSTUP_HOME = $env:REIMS_RUNTIME_RUSTUP_HOME
$env:XDG_DATA_HOME = $dataHome
$env:XDG_CACHE_HOME = $cacheHome
$env:REIMS_INSTALL_SKIP_HOST_CHECKS = '1'
$env:CARGO_NET_GIT_FETCH_WITH_CLI = 'true'
$env:GIT_TERMINAL_PROMPT = '0'

# Keep the checked-in dependency URLs and pins intact for the source archive.
# Both MSYS2 Git and Cargo's Git subprocesses use the Gitea mirrors.
$gitConfigIndex = [int]$env:GIT_CONFIG_COUNT
[Environment]::SetEnvironmentVariable("GIT_CONFIG_KEY_$gitConfigIndex", "url.$server/reims-go/.insteadOf")
[Environment]::SetEnvironmentVariable("GIT_CONFIG_VALUE_$gitConfigIndex", 'https://github.com/reims-go/')
$gitConfigIndex++
[Environment]::SetEnvironmentVariable("GIT_CONFIG_KEY_$gitConfigIndex", 'core.autocrlf')
[Environment]::SetEnvironmentVariable("GIT_CONFIG_VALUE_$gitConfigIndex", 'false')
$env:GIT_CONFIG_COUNT = [string]($gitConfigIndex + 1)

Checkout-Commit $runtimeRepo "$server/$Repository.git" $RuntimeCommit
git -C $runtimeRepo cat-file -e 'HEAD:reims-go-runtime.json'
$PSNativeCommandUseErrorActionPreference = $false
git -C $runtimeRepo submodule update --init --depth 1 vendor/qemu
$shallowSubmoduleExit = $LASTEXITCODE
$PSNativeCommandUseErrorActionPreference = $true
if ($shallowSubmoduleExit -ne 0) {
    git -C $runtimeRepo submodule update --init vendor/qemu
}

$pins = & (Join-Path $PSScriptRoot 'read-runtime-dependencies.ps1') -RuntimeRepo $runtimeRepo
Checkout-Commit $utilRepo $pins.Util.Url $pins.Util.Rev
Checkout-Commit $metalRepo $pins.Metal.Url $pins.Metal.Rev

$patchResult = Join-Path $BuildRoot 'patches.json'
$patchArguments = @(
    '-NoProfile', '-File', (Join-Path $PSScriptRoot 'apply-patch-series.ps1'),
    '-ReimsRepo', $runtimeRepo, '-UtilRepo', $utilRepo,
    '-Metal2VulkanRepo', $metalRepo, '-ResultFile', $patchResult
)
# The patch driver probes applicability via Git's deliberate exit status.
& pwsh @patchArguments
$patches = @((Get-Content -Raw -LiteralPath $patchResult | ConvertFrom-Json).applied)
New-Item -ItemType Directory -Path $cargoHome | Out-Null

if (git -C $metalRepo status --porcelain) {
    $metalPath = $metalRepo.Replace('\', '/')
    $cargoConfig = @"
[patch."$($pins.Metal.Url)"]
metal2vulkan = { path = "$metalPath/crates/metal2vulkan" }
metal2vulkan-runtime = { path = "$metalPath/crates/metal2vulkan-runtime" }
"@
    Set-Content -LiteralPath (Join-Path $cargoHome 'config.toml') -Value $cargoConfig -Encoding utf8
}

$env:MSYSTEM = 'CLANG64'
$env:CHERE_INVOKING = '1'
$env:MSYS2_PATH_TYPE = 'inherit'
$env:REIMS_PREVIEW_RUNTIME_REPO = $runtimeRepo
$env:REIMS_PREVIEW_TARGET_DIR = Join-Path $BuildRoot 't'
$env:REIMS_PREVIEW_UTIL_REPO = $utilRepo
$env:REIMS_PREVIEW_UTIL_PATCHED = if (git -C $utilRepo status --porcelain) { '1' } else { '0' }
$build = @'
set -euo pipefail
cd "$(cygpath -u "$REIMS_PREVIEW_RUNTIME_REPO")"
# The installer adds the dist pkg-config path to a colon-separated MSYS2 list.
export CARGO_TARGET_DIR="$(cygpath -u "$REIMS_PREVIEW_TARGET_DIR")"
bash scripts/install-ctl.sh --yes
if [[ "$REIMS_PREVIEW_UTIL_PATCHED" == 1 ]]; then
    toolchain="$(sed -n 's/^channel *= *"\([^"]*\)".*/\1/p' rust-toolchain.toml)"
    CC=clang CXX=clang++ AR=llvm-ar cargo +"$toolchain-x86_64-pc-windows-gnullvm" install \
        --locked --force --root "$CARGO_HOME" --path "$(cygpath -u "$REIMS_PREVIEW_UTIL_REPO")"
fi
'@
$gitConfigCount = $env:GIT_CONFIG_COUNT
$metalCache = Join-Path (Split-Path -Parent $env:REIMS_RUNTIME_RUSTUP_HOME) 'source-cache/metal2vulkan.git'
try {
    if (Test-Path -LiteralPath $metalCache -PathType Container) {
        $cachedType = & {
            $PSNativeCommandUseErrorActionPreference = $false
            git "--git-dir=$metalCache" cat-file -t $pins.Metal.Rev 2>$null
        }
        if ($cachedType -ceq 'commit') {
            $cacheUrl = ([uri]::new((Resolve-Path -LiteralPath $metalCache).ProviderPath)).AbsoluteUri
            # Match the full dependency URL so this overrides the organization mirror.
            [Environment]::SetEnvironmentVariable("GIT_CONFIG_KEY_$gitConfigCount", "url.$cacheUrl.insteadOf")
            [Environment]::SetEnvironmentVariable("GIT_CONFIG_VALUE_$gitConfigCount", $pins.Metal.Url)
            $env:GIT_CONFIG_COUNT = [string]([int]$gitConfigCount + 1)
            Write-Host "Using the runner Git cache for Metal2Vulkan $($pins.Metal.Rev)"
        }
    }
    & $bash --login -c $build
} finally {
    [Environment]::SetEnvironmentVariable("GIT_CONFIG_KEY_$gitConfigCount", $null)
    [Environment]::SetEnvironmentVariable("GIT_CONFIG_VALUE_$gitConfigCount", $null)
    $env:GIT_CONFIG_COUNT = $gitConfigCount
}

# A preview starts a new suspend compatibility family until exact restore
# compatibility is verified with the project's normal approval process.
$id = $RuntimeCommit.Substring(0, 7)
$packageOptions = @{
    ReimsRepo = $runtimeRepo
    UtilRepo = $utilRepo
    Metal2VulkanRepo = $metalRepo
    CargoHome = $cargoHome
    QemuDir = (Join-Path $dataHome 'reims-ctl/qemu/current')
    Msys2 = $msys2
    OutDir = $outDir
    TempRoot = $BuildRoot
    Channel = 'alpha'
    ReleaseId = $id
    SuspendCompatID = $id
    PackagingCommit = $PackagingCommit
    Patches = $patches
    SkipSymbols = $true
}
# The existing pack and gate scripts check their native subprocess statuses.
$PSNativeCommandUseErrorActionPreference = $false
& (Join-Path $PSScriptRoot 'pack-runtime.ps1') @packageOptions

$gateOptions = @{
    OutDir = $outDir
    Commit = $id
    RequireSlim = $true
    RequiredCapability = 'vm-suspend'
    RequiredSuspendCompatID = $id
    RequiredPackagingCommit = $PackagingCommit
    Zstd = $zstd
    AppliedPatches = $patches
    SkipSymbols = $true
}
& (Join-Path $PSScriptRoot 'check-runtime-alpha.ps1') @gateOptions
