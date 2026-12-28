[CmdletBinding(PositionalBinding = $false)]
param(
    [Parameter(Mandatory)] [string]$AssetDir,
    [Parameter(Mandatory)] [ValidatePattern('^[a-z0-9][a-z0-9.-]{0,63}$')] [string]$ReleaseId,
    [Parameter(Mandatory)] [string]$Zstd
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'stambha-runtime-files.ps1')
$tar = Join-Path $env:SystemRoot 'System32/tar.exe'
$assets = (Resolve-Path -LiteralPath $AssetDir).Path
$runtime = "reims-stambha-runtime-win-x64-$ReleaseId"
$sources = "reims-stambha-runtime-src-$ReleaseId"
$sums = Get-Content -LiteralPath (Join-Path $assets 'SHA256SUMS.txt')
foreach ($base in @($runtime, $sources)) {
    $name = "$base.tar.zst"
    $line = Get-Content -Raw -LiteralPath (Join-Path $assets "$name.sha256")
    $fields = $line.TrimEnd() -split '  ', 2
    if ($fields.Count -ne 2 -or $fields[1] -cne $name -or $line.TrimEnd() -cnotin $sums) {
        throw "Invalid or mismatched release checksum for $name"
    }
    Assert-StambhaHash (Join-Path $assets $name) $fields[0]
}

function Expand-StambhaAsset([string]$Stage, [string]$Name) {
    $tarball = Join-Path $Stage "$Name.tar"
    [void](Invoke-StambhaCommand $Zstd @('-d', '-q', (Join-Path $assets "$Name.tar.zst"), '-o', $tarball))
    $entries = @(Invoke-StambhaCommand $tar @('-tf', $tarball))
    $seen = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    foreach ($entry in $entries) {
        $normalized = $entry.TrimEnd('/')
        $segments = $normalized -split '/'
        if ($segments[0] -cne $Name -or $normalized -match '[\x00-\x1f:\\]' -or
            ($segments | Where-Object { $_ -in @('', '.', '..') }) -or !$seen.Add($normalized)) {
            throw "Unexpected path in ${Name}: $entry"
        }
    }
    $types = @(Invoke-StambhaCommand $tar @('-tvf', $tarball))
    if (($types.Count -ne $entries.Count) -or ($types | Where-Object { $_ -notmatch '^[-d]' })) {
        throw "Unexpected member type in $Name"
    }
    [void](Invoke-StambhaCommand $tar @('-xf', $tarball, '-C', $Stage))
    Remove-Item -LiteralPath $tarball
    Join-Path $Stage $Name
}

$parent = Split-Path -Parent $assets
$stage = Join-Path $parent ('.stambha-check-' + [guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($stage)
try {
    $payload = Expand-StambhaAsset $stage $runtime
    $source = Expand-StambhaAsset $stage $sources
    $manifest = Get-Content -Raw -LiteralPath (Join-Path $payload 'manifest.json') | ConvertFrom-Json -AsHashtable
    if ($manifest.schema_version -ne 2 -or $manifest.commit -cne $ReleaseId -or
        $manifest.kind -cne 'stambha-hosted' -or $manifest.runtime_api -cne '0.1.0' -or
        $manifest.platform -cne 'windows-x86_64' -or $manifest.channel -cne 'alpha' -or
        $manifest.source_package -cne "$sources.tar.zst" -or !$manifest.license) {
        throw 'Unexpected Stambha runtime manifest'
    }
    $files = @(Get-ChildItem -LiteralPath $payload -Force -Recurse -File)
    $bytes = [long](($files | Measure-Object Length -Sum).Sum)
    if ($files.Count -ne $manifest.file_count -or $bytes -ne $manifest.raw_bytes -or
        $manifest.sha256.Count -ne ($files.Count - 1) -or
        @($files | Where-Object { $_.Extension -ceq '.dll' }).Count -ne $manifest.dll_count) {
        throw 'Manifest file counts, byte count, or hash coverage do not match the archive'
    }
    foreach ($file in $files) {
        $relative = [IO.Path]::GetRelativePath($payload, $file.FullName).Replace('\', '/')
        if ($relative -ceq 'manifest.json') { continue }
        if (!(Test-StambhaPayloadPath $relative)) { throw "Unexpected runtime file: $relative" }
        Assert-StambhaHash $file.FullName $manifest.sha256[$relative]
    }
    foreach ($name in $StambhaRequiredFiles) {
        if (!$manifest.sha256[$name]) { throw "Missing runtime file: $name" }
    }

    $hasInstaller = [bool]$manifest.sha256[$StambhaInstallerFile]
    if ($hasInstaller -ne ($StambhaInstallerCapability -cin @($manifest.capabilities)) -or
        $hasInstaller -ne ('stela-dev' -cin @($manifest.components.name))) {
        throw 'Stela installer capability, executable, and provenance must agree'
    }

    $receipt = Get-Content -Raw -LiteralPath (Join-Path $source 'provenance.json') | ConvertFrom-Json -AsHashtable
    foreach ($field in @('components', 'patches')) {
        if (($receipt[$field] | ConvertTo-Json -Depth 8 -Compress) -cne
            ($manifest[$field] | ConvertTo-Json -Depth 8 -Compress)) { throw "Runtime and source $field differ" }
    }
    if ($receipt.sha256.Count -ne $manifest.sha256.Count -or
        ($manifest.sha256.Keys | Where-Object { $manifest.sha256[$_] -cne $receipt.sha256[$_] })) {
        throw 'Runtime and source payload digests differ'
    }
    foreach ($item in $receipt.sources) {
        if ($item.file -cnotmatch '^[A-Za-z0-9_-][A-Za-z0-9_.-]*\.tar\.(gz|xz|zst)$') {
            throw "Invalid source archive name: $($item.file)"
        }
        Assert-StambhaHash (Join-Path $source "sources/$($item.file)") $item.sha256
    }
    foreach ($patch in $receipt.patches) {
        if ($patch.name -cnotmatch '^[A-Za-z0-9_-][A-Za-z0-9_.-]*\.patch$') { throw "Invalid patch name: $($patch.name)" }
        Assert-StambhaHash (Join-Path $source "patches/$($patch.name)") $patch.sha256
    }
    if (!(Test-Path -LiteralPath (Join-Path $source 'BUILD.md') -PathType Leaf) -or
        $receipt.msys2_source -cnotin @($receipt.sources | ForEach-Object { $_.file })) {
        throw 'Missing build instructions or MSYS2 corresponding source'
    }

    $version = Test-StambhaExecutables $payload
    if ($version -cne $manifest.qemu_version) { throw 'QEMU version differs from the manifest' }

    $media = Join-Path $stage 'probe-media'
    $vm = Join-Path $stage 'probe-vm'
    [void][IO.Directory]::CreateDirectory((Join-Path $media 'EFI/BOOT'))
    [void][IO.Directory]::CreateDirectory((Join-Path $media 'EFI/stela'))
    Copy-Item -LiteralPath (Join-Path $payload 'firmware/stambha.efi') -Destination (Join-Path $media 'EFI/BOOT/BOOTX64.EFI')
    Write-StambhaText (Join-Path $media 'EFI/stela/stela.cfg') "# Packaging boot-plan probe`n"
    $qemu = Join-Path $payload 'qemu/bin/qemu-system-x86_64.exe'
    $engine = Join-Path $payload 'bin/stambha-engine.exe'
    $plan = (Invoke-StambhaCommand $engine @(
        'boot-plan', '--qemu', $qemu,
        '--firmware-code', (Join-Path $payload 'firmware/edk2-code.fd'),
        '--firmware-vars', (Join-Path $payload 'firmware/edk2-vars.fd'),
        '--vm-dir', $vm, '--memory-mib', '8192', '--cpus', '4', '--boot-volume', $media
    )) | ConvertFrom-Json
    if ($plan.runtime_api -cne '0.1.0' -or $plan.exe_path -ne $qemu -or $plan.work_dir -ne $vm -or
        !$plan.args.Count -or !(Test-Path -LiteralPath (Join-Path $vm 'uefi-vars.fd') -PathType Leaf)) {
        throw 'The bundled engine did not produce the expected EDK2 boot plan'
    }
    Write-Host "PASS $ReleaseId runtime, source, payload hashes, engine, boot plan and $version"
} finally {
    if ((Split-Path -Parent ([IO.Path]::GetFullPath($stage))) -eq $parent) {
        Remove-Item -LiteralPath $stage -Recurse -Force
    }
}
