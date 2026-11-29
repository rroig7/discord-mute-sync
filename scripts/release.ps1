<#
.SYNOPSIS
    Bumps the version, builds, tags, pushes, and publishes a GitHub release
    with discord-mute-sync.exe attached. Running apps then offer the update.

.EXAMPLE
    .\scripts\release.ps1                   # 0.1.0 -> 0.1.1
    .\scripts\release.ps1 minor             # 0.1.0 -> 0.2.0
    .\scripts\release.ps1 -Version 1.0.0
    .\scripts\release.ps1 -Notes "Fixes the mic picker"
    .\scripts\release.ps1 -IncludeChanges   # also commit uncommitted changes
    .\scripts\release.ps1 -DryRun           # build and test only; publish nothing

.NOTES
    Needs git, cargo, and the GitHub CLI (gh) logged in. Works in Windows
    PowerShell 5.1 and PowerShell 7. If execution policy blocks it, run:
    powershell -ExecutionPolicy Bypass -File .\scripts\release.ps1
#>
[CmdletBinding()]
param(
    [Parameter(Position = 0)]
    [ValidateSet('patch', 'minor', 'major')]
    [string]$Bump = 'patch',

    # An exact version instead of a bump, e.g. 1.0.0.
    [string]$Version,

    # Release notes. Without them, GitHub generates notes from the commits.
    [string]$Notes,

    # Commit uncommitted changes as part of the release commit.
    [switch]$IncludeChanges,

    # Bump, test, and build, then undo the version bump. Nothing is pushed.
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
$repo = 'rroig7/discord-mute-sync'
$root = Split-Path $PSScriptRoot -Parent
# Honors CARGO_TARGET_DIR, like cargo itself.
$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root 'target' }
$exe = Join-Path ([System.IO.Path]::GetFullPath($targetDir)) 'release\discord-mute-sync.exe'
Set-Location $root

function Step([string]$text) { Write-Host "==> $text" -ForegroundColor Cyan }

# Runs a native command and stops on a non-zero exit code.
function Run {
    param([Parameter(Mandatory)][string]$Command, [string[]]$Arguments = @())
    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "'$Command $($Arguments -join ' ')' failed (exit code $LASTEXITCODE)."
    }
}

function Read-CargoVersion {
    $match = Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' |
        Select-Object -First 1
    if (-not $match) { throw 'No version line found in Cargo.toml.' }
    return $match.Matches[0].Groups[1].Value
}

function Set-CargoVersion([string]$newVersion) {
    $path = Join-Path $root 'Cargo.toml'
    $text = [System.IO.File]::ReadAllText($path)
    $regex = [regex]'(?m)^version\s*=\s*"[^"]+"'
    $text = $regex.Replace($text, "version = `"$newVersion`"", 1)
    # UTF-8 without a BOM, which Cargo expects.
    [System.IO.File]::WriteAllText($path, $text, (New-Object System.Text.UTF8Encoding $false))
}

function Get-NextVersion([string]$current, [string]$bump) {
    $core = ($current -split '[-+]')[0]
    $parts = @($core.Split('.') | ForEach-Object { [int]$_ })
    while ($parts.Count -lt 3) { $parts += 0 }
    switch ($bump) {
        'major' { return "$($parts[0] + 1).0.0" }
        'minor' { return "$($parts[0]).$($parts[1] + 1).0" }
        default { return "$($parts[0]).$($parts[1]).$($parts[2] + 1)" }
    }
}

# The tray app locks its exe, so a running copy from target\release has to
# close before cargo can replace it. Returns $true if one was running.
function Stop-BuiltTray {
    $running = @(Get-Process -Name 'discord-mute-sync' -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and ($_.Path -ieq $exe) })
    if ($running.Count -eq 0) { return $false }
    Step 'Closing the running tray app so the exe can be rebuilt'
    foreach ($process in $running) {
        # Ask it to quit (so it removes its tray icon), then force.
        try {
            Add-Type -Namespace DmsRelease -Name Win32 -MemberDefinition @'
[DllImport("user32.dll", CharSet = CharSet.Unicode)]
public static extern System.IntPtr FindWindowW(string cls, string title);
[DllImport("user32.dll")]
public static extern bool PostMessageW(System.IntPtr hwnd, uint msg, System.IntPtr w, System.IntPtr l);
'@ -ErrorAction SilentlyContinue
            $hwnd = [DmsRelease.Win32]::FindWindowW('DiscordMuteSyncTray', $null)
            if ($hwnd -ne [System.IntPtr]::Zero) {
                # WM_CLOSE
                $null = [DmsRelease.Win32]::PostMessageW($hwnd, 0x0010, [System.IntPtr]::Zero, [System.IntPtr]::Zero)
            }
        } catch { }
        if (-not $process.WaitForExit(5000)) { Stop-Process -Id $process.Id -Force }
    }
    return $true
}

# --- Checks ---------------------------------------------------------------

Step 'Checking tools and repository state'
foreach ($tool in 'git', 'cargo', 'gh') {
    if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) { throw "$tool is not installed or not on PATH." }
}
if (-not $DryRun) {
    & gh auth status *> $null
    if ($LASTEXITCODE -ne 0) { throw 'The GitHub CLI is not logged in. Run: gh auth login' }
}

$branch = (& git rev-parse --abbrev-ref HEAD).Trim()
if ($branch -ne 'main') { throw "Releases are made from main, but you're on '$branch'." }

$dirty = @(& git status --porcelain)
if ($dirty.Count -gt 0 -and -not $IncludeChanges) {
    Write-Host ($dirty -join "`n")
    throw 'You have uncommitted changes. Commit them first, or pass -IncludeChanges to commit them with the release.'
}

if (-not $DryRun) {
    Run git @('fetch', '--quiet', 'origin', 'main')
    $behind = [int]((& git rev-list --count 'HEAD..origin/main').Trim())
    if ($behind -gt 0) { throw "main is $behind commit(s) behind origin/main. Pull first." }

    $visibility = (& gh repo view $repo --json visibility --jq '.visibility').Trim()
    if ($visibility -ne 'PUBLIC') {
        Write-Warning "$repo is $visibility. Installed apps can only see releases of a public repo."
    }
}

# --- Version --------------------------------------------------------------

$current = Read-CargoVersion
$next = if ($Version) { $Version.TrimStart('v', 'V') } else { Get-NextVersion $current $Bump }
if ($next -notmatch '^\d+\.\d+\.\d+$') { throw "'$next' isn't a version like 1.2.3." }
$tag = "v$next"
if (& git tag --list $tag) { throw "Tag $tag already exists." }
Step "Releasing $tag (was $current)"

# Exact copies, so a dry run or a failure puts everything back as it was.
$manifestPath = Join-Path $root 'Cargo.toml'
$lockPath = Join-Path $root 'Cargo.lock'
$savedManifest = [System.IO.File]::ReadAllBytes($manifestPath)
$savedLock = [System.IO.File]::ReadAllBytes($lockPath)

$wasRunning = $false
$bumped = $false
try {
    Set-CargoVersion $next
    $bumped = $true

    # --- Build ------------------------------------------------------------

    Step 'Running tests'
    Run cargo @('test', '--quiet')

    $wasRunning = Stop-BuiltTray
    Step 'Building the release exe'
    Run cargo @('build', '--release')
    if (-not (Test-Path $exe)) { throw "The build didn't produce $exe." }
    $size = [math]::Round((Get-Item $exe).Length / 1MB, 1)
    Write-Host "    $exe ($size MB)"

    if ($DryRun) {
        Step "Dry run finished. $tag would be published with the exe above."
        return
    }

    # --- Publish ----------------------------------------------------------

    Step 'Committing and tagging'
    if ($IncludeChanges) { Run git @('add', '--all') } else { Run git @('add', 'Cargo.toml', 'Cargo.lock') }
    Run git @('commit', '--quiet', '-m', "Release $tag")
    $bumped = $false
    Run git @('tag', '-a', $tag, '-m', $tag)

    Step 'Pushing to GitHub'
    Run git @('push', '--quiet', 'origin', 'main')
    Run git @('push', '--quiet', 'origin', $tag)

    Step 'Creating the GitHub release'
    $releaseArgs = @('release', 'create', $tag, $exe, '--repo', $repo, '--title', $tag)
    if ($Notes) { $releaseArgs += @('--notes', $Notes) } else { $releaseArgs += '--generate-notes' }
    Run gh $releaseArgs

    Step "Done: https://github.com/$repo/releases/tag/$tag"
}
finally {
    if ($bumped) {
        # Dry run or failure before the commit: put the old version back.
        [System.IO.File]::WriteAllBytes($manifestPath, $savedManifest)
        [System.IO.File]::WriteAllBytes($lockPath, $savedLock)
    }
    if ($wasRunning -and (Test-Path $exe)) {
        Step 'Starting the tray app again'
        Start-Process -FilePath $exe
    }
}
