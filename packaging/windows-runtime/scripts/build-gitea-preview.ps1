[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BuildRoot,
    [Parameter(Mandatory)][uri]$ServerUrl,
    [Parameter(Mandatory)][ValidatePattern('^reims-go/reims-vgpu$')][string]$Repository,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{40}$')][string]$RuntimeCommit,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{40}$')][string]$PackagingCommit,
    [ValidatePattern('^[1-9][0-9]*-[1-9][0-9]*$')][string]$ResumeFrom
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

if ($ServerUrl.Scheme -ne 'https' -or $ServerUrl.UserInfo -or $ServerUrl.Query -or $ServerUrl.Fragment) {
    throw 'The preview build requires the HTTPS URL of the Gitea instance'
}
if (-not $env:REIMS_RUNTIME_RUSTUP_HOME -or
    -not (Test-Path -LiteralPath $env:REIMS_RUNTIME_RUSTUP_HOME -PathType Container)) {
    throw 'REIMS_RUNTIME_RUSTUP_HOME must point to the runner Rustup toolchains'
}

$msys2 = $env:REIMS_RUNTIME_MSYS2
$bash = Get-PathBelow $msys2 'usr/bin/bash.exe'
. (Join-Path $PSScriptRoot 'runtime-zstd.ps1')
$zstd = Resolve-Zstd -Msys2 $msys2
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
$env:REIMS_INSTALL_SKIP_ARM64 = '1'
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

function Invoke-PreviewPackaging([string]$InputRoot) {
    $patchResult = Join-Path $InputRoot 'patches.json'
    $patches = @((Get-Content -Raw -LiteralPath $patchResult | ConvertFrom-Json).applied)
    # A preview starts a new suspend compatibility family until exact restore
    # compatibility is verified with the project's normal approval process.
    $id = $RuntimeCommit.Substring(0, 7)
    $packageOptions = @{
        ReimsRepo = (Join-Path $InputRoot 'runtime')
        RuntimeSourceUrl = "$server/$Repository"
        UtilRepo = (Join-Path $InputRoot 'reims-util')
        Metal2VulkanRepo = (Join-Path $InputRoot 'metal2vulkan')
        CargoHome = (Join-Path $InputRoot 'cargo')
        QemuDir = (Join-Path $InputRoot 'data/reims-ctl/qemu/current')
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
        RuntimeFeaturesFile = (Join-Path $InputRoot 'runtime/reims-go-runtime.json')
        Zstd = $zstd
        AppliedPatches = $patches
        SkipSymbols = $true
    }
    & (Join-Path $PSScriptRoot 'check-runtime-alpha.ps1') @gateOptions
}

if ($ResumeFrom) {
    $volume = [IO.Path]::GetPathRoot((Resolve-Path -LiteralPath $BuildRoot).ProviderPath)
    $previous = Join-Path $volume "rr$ResumeFrom"
    $item = Get-Item -LiteralPath $previous -Force
    if (!$item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        $item.FullName -cne $previous -or $previous -ceq $BuildRoot) {
        throw 'The retained Windows build directory is invalid'
    }
    if ((git -C (Join-Path $previous 'runtime') rev-parse HEAD) -cne $RuntimeCommit) {
        throw 'The retained checkout was built from a different runtime commit'
    }
    $patchTree = 'HEAD:packaging/windows-runtime/patches'
    if ((git -C (Join-Path $previous 'packaging') rev-parse $patchTree) -cne
        (git -C $PSScriptRoot rev-parse $patchTree)) {
        throw 'The retained checkout used a different patch queue'
    }
    Write-Host "Resuming packaging of $RuntimeCommit from $previous"
    Invoke-PreviewPackaging $previous
    return
}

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
$env:REIMS_PREVIEW_METAL_CACHE = Join-Path (Split-Path -Parent $env:REIMS_RUNTIME_RUSTUP_HOME) 'source-cache/metal2vulkan.git'
$env:REIMS_PREVIEW_METAL_URL = $pins.Metal.Url
$env:REIMS_PREVIEW_METAL_REV = $pins.Metal.Rev
$build = @'
set -euo pipefail
cd "$(cygpath -u "$REIMS_PREVIEW_RUNTIME_REPO")"
# The installer adds the dist pkg-config path to a colon-separated MSYS2 list.
export CARGO_TARGET_DIR="$(cygpath -u "$REIMS_PREVIEW_TARGET_DIR")"
# The installer and Cargo use MSYS Git, whose file URLs use a POSIX drive path.
if cache="$(cygpath -u "$REIMS_PREVIEW_METAL_CACHE")" && [[ -d "$cache" ]]; then
    cache_url="file://$cache"
    if [[ "$(git --git-dir="$cache" cat-file -t "$REIMS_PREVIEW_METAL_REV" 2>/dev/null)" == commit ]] &&
        git ls-remote --exit-code "$cache_url" HEAD >/dev/null 2>&1; then
        index="${GIT_CONFIG_COUNT:-0}"
        export "GIT_CONFIG_KEY_$index=url.$cache_url.insteadOf"
        export "GIT_CONFIG_VALUE_$index=$REIMS_PREVIEW_METAL_URL"
        export GIT_CONFIG_COUNT=$((index + 1))
        printf 'Using the runner Git cache for Metal2Vulkan %s\n' "$REIMS_PREVIEW_METAL_REV"
    fi
fi
bash scripts/install-ctl.sh --yes
if [[ "$REIMS_PREVIEW_UTIL_PATCHED" == 1 ]]; then
    toolchain="$(sed -n 's/^channel *= *"\([^"]*\)".*/\1/p' rust-toolchain.toml)"
    CC=clang CXX=clang++ AR=llvm-ar cargo +"$toolchain-x86_64-pc-windows-gnullvm" install \
        --locked --force --root "$CARGO_HOME" --path "$(cygpath -u "$REIMS_PREVIEW_UTIL_REPO")"
fi
'@
& $bash --login -c $build

Invoke-PreviewPackaging $BuildRoot
