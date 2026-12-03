[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Destination
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
if ($PSVersionTable.PSVersion.Major -le 5) {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
}

# FidelityFX SDK v2.4.0 tag resolves to this immutable, verified Git commit.
$Repository = 'GPUOpen-LibrariesAndSDKs/FidelityFX-SDK'
$Commit = '7539ae8b6568ad29ed78a753404351daf3b5cca7'
$RawRoot = "https://raw.githubusercontent.com/$Repository/$Commit"
$SdkRoot = Split-Path -Parent ([IO.Path]::GetFullPath($Destination))

$Files = @(
    @{ Name = 'amd_fidelityfx_denoiser_dx12.dll'; Size = 8993552; Sha = '44b7655a740017a087c745966d98a6a834e59f12' },
    @{ Name = 'amd_fidelityfx_framegeneration_dx12.dll'; Size = 29679376; Sha = '445674331676665f18b5acd1b3c8621629cb0e75' },
    @{ Name = 'amd_fidelityfx_framegeneration_vk.dll'; Size = 36806928; Sha = 'ed7b4c7552821bed77b2839129a8c19514781835' },
    @{ Name = 'amd_fidelityfx_loader_dx12.dll'; Size = 39184; Sha = 'f1afee09dd3bcded005c722b1e94befb3ee3f9e6' },
    @{ Name = 'amd_fidelityfx_loader_dx12.lib'; Size = 2880; Sha = '560578d2bcad46bd8070e47482b2513093952cbd' },
    @{ Name = 'amd_fidelityfx_loader_vk.dll'; Size = 39184; Sha = 'fb9877780927cd41ee0a25d5cd9314da118ddd27' },
    @{ Name = 'amd_fidelityfx_loader_vk.lib'; Size = 2846; Sha = 'ea43707b1610af9606bc686f4aaaf7a4db4cf2e2' },
    @{ Name = 'amd_fidelityfx_radiancecache_dx12.dll'; Size = 800528; Sha = '5a74d819fbe1c2e986391a43ae7ab15a016376ef' },
    @{ Name = 'amd_fidelityfx_upscaler_dx12.dll'; Size = 57664272; Sha = '6d01d9f52c412fc336350f04e948eb1bee196a38' },
    @{ Name = 'amd_fidelityfx_upscaler_vk.dll'; Size = 36135696; Sha = '9e2fade37c51fc2fd6323218bf3d736969e9dd2a' }
)
$License = @{
    Name = 'LICENSE.md'
    RelativePath = 'Kits/FidelityFX/docs/license.md'
    Size = 65770
    Sha = 'aef7adddbcf121c1f7f1248fe97de0f7f7a3d719'
}

function Get-GitBlobSha1 {
    param([Parameter(Mandatory = $true)][string]$Path)

    $stream = [IO.File]::OpenRead($Path)
    $sha1 = [Security.Cryptography.SHA1]::Create()
    try {
        $header = [Text.Encoding]::ASCII.GetBytes("blob $($stream.Length)`0")
        [void]$sha1.TransformBlock($header, 0, $header.Length, $header, 0)
        $buffer = New-Object byte[] (1024 * 1024)
        while (($read = $stream.Read($buffer, 0, $buffer.Length)) -gt 0) {
            [void]$sha1.TransformBlock($buffer, 0, $read, $buffer, 0)
        }
        [void]$sha1.TransformFinalBlock([byte[]]@(), 0, 0)
        return ([BitConverter]::ToString($sha1.Hash)).Replace('-', '').ToLowerInvariant()
    }
    finally {
        $stream.Dispose()
        $sha1.Dispose()
    }
}

function Install-PinnedFile {
    param(
        [Parameter(Mandatory = $true)]$Entry,
        [Parameter(Mandatory = $true)][string]$Uri,
        [Parameter(Mandatory = $true)][string]$OutputPath,
        [Parameter(Mandatory = $true)][string]$StagingDirectory
    )

    if (Test-Path -LiteralPath $OutputPath -PathType Leaf) {
        $existing = Get-Item -LiteralPath $OutputPath
        if ($existing.Length -eq $Entry.Size) {
            $existingSha = Get-GitBlobSha1 -Path $OutputPath
            if ($existingSha -eq $Entry.Sha) {
                Write-Host "Verified: $($Entry.Name)"
                return
            }
        }
    }

    $stagedPath = Join-Path $StagingDirectory $Entry.Name
    $verified = $false
    for ($attempt = 1; $attempt -le 3; $attempt++) {
        Remove-Item -LiteralPath $stagedPath -Force -ErrorAction SilentlyContinue
        try {
            Write-Host "Downloading $($Entry.Name) (attempt $attempt/3)..."
            Invoke-WebRequest -Uri $Uri -OutFile $stagedPath -UseBasicParsing -TimeoutSec 300 -Headers @{
                'User-Agent' = 'VIctory-FidelityFX-SDK-Bootstrap'
            }

            $download = Get-Item -LiteralPath $stagedPath
            if ($download.Length -ne $Entry.Size) {
                throw "$($Entry.Name): expected $($Entry.Size) bytes, received $($download.Length)"
            }
            $downloadSha = Get-GitBlobSha1 -Path $stagedPath
            if ($downloadSha -ne $Entry.Sha) {
                throw "$($Entry.Name): Git blob SHA-1 mismatch (expected $($Entry.Sha), received $downloadSha)"
            }
            $verified = $true
            break
        }
        catch {
            if ($attempt -eq 3) { throw }
            Write-Warning "$($Entry.Name): $($_.Exception.Message); retrying"
            Start-Sleep -Seconds (2 * $attempt)
        }
    }
    if (-not $verified) {
        throw "$($Entry.Name): download could not be verified"
    }

    Move-Item -LiteralPath $stagedPath -Destination $OutputPath -Force
    Write-Host "Installed and verified: $($Entry.Name)"
}

$Destination = [IO.Path]::GetFullPath($Destination)
New-Item -ItemType Directory -Path $SdkRoot -Force | Out-Null
New-Item -ItemType Directory -Path $Destination -Force | Out-Null
$StagingDirectory = Join-Path $SdkRoot ('.fidelityfx-stage-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $StagingDirectory -Force | Out-Null

try {
    foreach ($entry in $Files) {
        $uri = "$RawRoot/Kits/FidelityFX/signedbin/$($entry.Name)"
        $outputPath = Join-Path $Destination $entry.Name
        Install-PinnedFile -Entry $entry -Uri $uri -OutputPath $outputPath -StagingDirectory $StagingDirectory
    }

    $licenseUri = "$RawRoot/$($License.RelativePath)"
    $licensePath = Join-Path $SdkRoot $License.Name
    Install-PinnedFile -Entry $License -Uri $licenseUri -OutputPath $licensePath -StagingDirectory $StagingDirectory

    Write-Host "FidelityFX SDK v2.4.0 signed binaries are ready: $Destination"
}
finally {
    Remove-Item -LiteralPath $StagingDirectory -Recurse -Force -ErrorAction SilentlyContinue
}
