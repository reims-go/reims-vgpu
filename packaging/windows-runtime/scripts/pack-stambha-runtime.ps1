[CmdletBinding(PositionalBinding = $false)]
param(
    [Parameter(Mandatory)] [string]$InputRoot,
    [Parameter(Mandatory)] [string]$OutDir,
    [Parameter(Mandatory)] [ValidatePattern('^[a-z0-9][a-z0-9.-]{0,63}$')] [string]$ReleaseId,
    [string]$Msys2 = "$env:SystemDrive/msys64",
    [ValidateRange(1, 12)] [int]$ZstdLevel = 6
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'runtime-zstd.ps1')
. (Join-Path $PSScriptRoot 'stambha-runtime-files.ps1')
$zstd = Resolve-Zstd $Msys2
$tar = Join-Path $env:SystemRoot 'System32/tar.exe'
$input = (Resolve-Path -LiteralPath $InputRoot).Path
$out = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutDir)
if (Test-Path -LiteralPath $out) { throw "Output directory already exists: $out" }
$payload = Join-Path $input 'payload'
$receiptPath = Join-Path $input 'provenance.json'
$receipt = Get-Content -LiteralPath $receiptPath -Raw | ConvertFrom-Json -AsHashtable
if ($receipt.schema_version -ne 1) { throw 'Unsupported provenance.json schema' }

$srcFiles = @{}
foreach ($source in $receipt.sources) {
    $name = $source.file
    if ($name -cnotmatch '^[A-Za-z0-9_-][A-Za-z0-9_.-]*\.tar\.(gz|xz|zst)$' -or $srcFiles.ContainsKey($name)) {
        throw "Invalid or duplicate corresponding source archive: $name"
    }
    $path = Join-Path $input "sources/$name"
    Assert-StambhaHash $path $source.sha256
    $srcFiles.Add($name, $path)
}
if (!$receipt.msys2_source -or !$srcFiles.ContainsKey($receipt.msys2_source)) {
    throw 'The MSYS2 corresponding source archive is required'
}

$componentNames = @('reims-vgpu', 'qemu', 'qemu-img', 'metal2vulkan', 'stela', 'stambha-engine', 'edk2-code', 'edk2-vars')
$capabilities = @('stambha.uefi', 'stambha.qemu.boot-plan', 'stambha.hosted-reims')
if (Test-Path -LiteralPath (Join-Path $payload $StambhaInstallerFile) -PathType Leaf) {
    $componentNames += 'stela-dev'
    $capabilities += $StambhaInstallerCapability
}
$components = @{}
foreach ($component in $receipt.components) {
    $name = $component.name
    if ($name -cnotin $componentNames -or $components.ContainsKey($name) -or
        $component.repo -cnotmatch '^https://[^\s]+$' -or $component.commit -cnotmatch '^[0-9a-f]{40}$' -or
        ($component.base_commit -and $component.base_commit -cnotmatch '^[0-9a-f]{40}$') -or
        !$component.source -or !$srcFiles.ContainsKey($component.source)) {
        throw "Invalid, duplicate or incomplete provenance for $name"
    }
    $components.Add($name, $component)
}
foreach ($name in $componentNames) {
    if (!$components.ContainsKey($name)) { throw "Missing provenance for $name" }
}

$patchNames = @{}
foreach ($patch in $receipt.patches) {
    $name = $patch.name
    if ($name -cnotmatch '^[A-Za-z0-9_-][A-Za-z0-9_.-]*\.patch$' -or $patchNames.ContainsKey($name) -or
        $patch.target -cnotin $componentNames) { throw "Invalid or duplicate patch: $name" }
    $path = Join-Path $input "patches/$name"
    Assert-StambhaHash $path $patch.sha256
    $patchNames.Add($name, $path)
}
if (!$patchNames.Count) { throw 'The hosted runtime must declare its applied patches' }

$files = @{}
foreach ($item in Get-ChildItem -LiteralPath $payload -Force -Recurse) {
    if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Reparse points are not supported in the runtime payload: $($item.FullName)"
    }
    if ($item.PSIsContainer) { continue }
    $relative = [IO.Path]::GetRelativePath($payload, $item.FullName).Replace('\', '/')
    if (!(Test-StambhaPayloadPath $relative)) { throw "Unexpected runtime file: $relative" }
    $files.Add($relative, $item)
}
foreach ($name in $StambhaRequiredFiles) {
    if (!$files.ContainsKey($name)) { throw "Missing runtime file: $name" }
}
if ($files.Count -ne $receipt.sha256.Count) { throw 'Provenance SHA256 keys differ from runtime files' }
foreach ($name in $files.Keys) { Assert-StambhaHash $files[$name].FullName $receipt.sha256[$name] }

function New-StambhaArchive([string]$Stage, [string]$Name, [string]$Assets) {
    $tarball = Join-Path $Stage "$Name.tar"
    [void](Invoke-StambhaCommand $tar @('-cf', $tarball, '-C', $Stage, $Name))
    $archive = Join-Path $Assets "$Name.tar.zst"
    [void](Invoke-StambhaCommand $zstd @('-q', '-T2', "-$ZstdLevel", $tarball, '-o', $archive))
    Remove-Item -LiteralPath $tarball
    "$Name.tar.zst"
}

$parent = Split-Path -Parent $out
[void][IO.Directory]::CreateDirectory($parent)
$stage = Join-Path $parent ('.stambha-pack-' + [guid]::NewGuid().ToString('N'))
try {
    $assets = Join-Path $stage 'assets'
    $runtimeName = "reims-stambha-runtime-win-x64-$ReleaseId"
    $sourceName = "reims-stambha-runtime-src-$ReleaseId"
    $runtimeDir = Join-Path $stage $runtimeName
    $sourceDir = Join-Path $stage $sourceName
    foreach ($dir in @($assets, $runtimeDir, "$sourceDir/sources", "$sourceDir/patches", "$sourceDir/packaging/scripts")) {
        [void][IO.Directory]::CreateDirectory($dir)
    }
    $hashes = [ordered]@{}
    $payloadBytes = [long]0
    foreach ($name in $files.Keys | Sort-Object) {
        $dest = Join-Path $runtimeDir $name
        [void][IO.Directory]::CreateDirectory((Split-Path -Parent $dest))
        Copy-Item -LiteralPath $files[$name].FullName -Destination $dest
        Assert-StambhaHash $dest $receipt.sha256[$name]
        $hashes[$name] = $receipt.sha256[$name]
        $payloadBytes += $files[$name].Length
    }
    $qemuVersion = Test-StambhaExecutables $runtimeDir
    $manifest = [ordered]@{
        schema_version     = 2
        name               = $runtimeName
        platform           = 'windows-x86_64'
        kind               = 'stambha-hosted'
        runtime_api        = '0.1.0'
        commit             = $ReleaseId
        channel            = 'alpha'
        origin             = 'third-party'
        publisher          = 'Reims-Go'
        license            = 'GPL-2.0-only and GPL-3.0-or-later with other component licenses; see NOTICE.md and licenses/'
        upstream_repo      = $components['reims-vgpu'].repo
        full_commit        = $components['reims-vgpu'].commit
        vendor_qemu_commit = $components.qemu.commit
        qemu_version       = $qemuVersion
        metal2vulkan_commit = $components.metal2vulkan.commit
        source_package     = "$sourceName.tar.zst"
        patches            = @($receipt.patches)
        components         = @($receipt.components)
        capabilities       = $capabilities
        built_at           = [DateTimeOffset]::UtcNow.ToString('O')
        file_count         = $files.Count + 1
        dll_count          = @($files.Keys | Where-Object { $_.EndsWith('.dll') }).Count
        raw_bytes          = $payloadBytes
        sha256             = $hashes
    }
    $manifestPath = Join-Path $runtimeDir 'manifest.json'
    do {
        $previous = $manifest.raw_bytes
        Write-StambhaText $manifestPath (($manifest | ConvertTo-Json -Depth 8) + "`n")
        $manifest.raw_bytes = $payloadBytes + (Get-Item -LiteralPath $manifestPath).Length
    } until ($manifest.raw_bytes -eq $previous)

    function Write-AssetSum([string]$Name) {
        $line = "$(Get-StambhaHash (Join-Path $assets $name))  $name`n"
        Write-StambhaText (Join-Path $assets "$name.sha256") $line
        $line
    }

    $runtimeAsset = New-StambhaArchive $stage $runtimeName $assets
    $runtimeSum = Write-AssetSum $runtimeAsset
    Write-Host "Runtime staged for host smoke testing: $(Join-Path $assets $runtimeAsset)"

    foreach ($name in $srcFiles.Keys) {
        Copy-Item -LiteralPath $srcFiles[$name] -Destination (Join-Path $sourceDir "sources/$name")
    }
    foreach ($name in $patchNames.Keys) {
        Copy-Item -LiteralPath $patchNames[$name] -Destination (Join-Path $sourceDir "patches/$name")
    }
    Copy-Item -LiteralPath $receiptPath, (Join-Path $input 'BUILD.md') -Destination $sourceDir
    Copy-Item -LiteralPath (Join-Path (Split-Path -Parent $PSScriptRoot) 'LICENSE') -Destination "$sourceDir/packaging"
    foreach ($name in @('runtime-zstd.ps1', 'stambha-runtime-files.ps1', 'pack-stambha-runtime.ps1', 'check-stambha-runtime.ps1')) {
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot $name) -Destination "$sourceDir/packaging/scripts"
    }

    $sourceAsset = New-StambhaArchive $stage $sourceName $assets
    $sums = @($runtimeSum, (Write-AssetSum $sourceAsset))
    Write-StambhaText (Join-Path $assets 'SHA256SUMS.txt') ($sums -join '')

    & (Join-Path $PSScriptRoot 'check-stambha-runtime.ps1') -AssetDir $assets -ReleaseId $ReleaseId -Zstd $zstd
    [IO.Directory]::Move($assets, $out)
    Write-Host "Packaged Stambha preview: $out"
} finally {
    if ((Split-Path -Parent ([IO.Path]::GetFullPath($stage))) -eq $parent -and
        (Test-Path -LiteralPath $stage -PathType Container)) { Remove-Item -LiteralPath $stage -Recurse -Force }
}
