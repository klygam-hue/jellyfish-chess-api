[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidatePattern('^v\d{4}\.(0[1-9]|1[0-2])$')][string]$Tag
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$root = Split-Path $PSScriptRoot
$work = Join-Path ([IO.Path]::GetTempPath()) "jellyfish-$([guid]::NewGuid())"
$priorDatabase = $env:JELLYFISH_TRAINING_DB
$priorMemory = $env:JELLYFISH_MEMORY_PATH
Push-Location $root
try {
    $package = Join-Path $work jellyfish
    $assets = Join-Path $work assets
    New-Item -ItemType Directory -Path "$package/native/build","$package/rust-api/target/release","$package/data",$assets -Force | Out-Null
    $engine = 'rust-api/target/release/jellyfish-api.exe'
    $manifest = Get-Content native/build/build.json -Raw | ConvertFrom-Json
    if ($manifest.binary -notmatch '^jellyfish_native_[a-f0-9]+_r\d+\.dll$') { throw 'Build a portable native engine first' }
    $binary = "native/build/$($manifest.binary)"
    if ((Get-FileHash $binary).Hash -ne $manifest.binary_sha256) { throw 'Engine checksum mismatch' }
    $networkHash = (Get-FileHash native/vendor/akimbo-v1.bin).Hash
    if ($networkHash -ne '427ec8722bbadc8799c0b1d6a9bce725d4fe17df0a706bff17bab067466e4139') { throw 'Network checksum mismatch' }
    Copy-Item $engine "$package/$engine"
    Copy-Item $binary "$package/$binary"
    $manifest.compiler = @('zig','c++')
    $manifest | ConvertTo-Json -Depth 6 | Set-Content "$package/native/build/build.json" -Encoding utf8
    Copy-Item README.md,LICENSE,NOTICE.md,THIRD_PARTY.md,uci.bat $package
    Copy-Item native/vendor "$package/native/vendor" -Recurse
    $profile = "$package/data/evaluation.sqlite3"
    if (Test-Path previous/evaluation.sqlite3) {
        $prior = Get-Content previous/training.json -Raw | ConvertFrom-Json
        if ($prior.network_sha256 -eq $networkHash) { Copy-Item previous/evaluation.sqlite3 $profile }
    }
    $env:JELLYFISH_TRAINING_DB = $profile
    $env:JELLYFISH_MEMORY_PATH = ':memory:'
    $seed = [int]($Tag.Substring(1).Replace('.', ''))
    $report = & "./$engine" train --games 48 --pairs 24 --nodes 40000 --max-plies 240 --seed $seed | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0 -or $report.promoted -isnot [bool] -or $report.positions -lt 32) { throw 'Invalid training report' }
    $report.PSObject.Properties.Remove('database')
    $report | Add-Member -NotePropertyName network_sha256 -NotePropertyValue $networkHash
    $hasProfile = Test-Path -LiteralPath $profile
    $report | Add-Member -NotePropertyName has_profile -NotePropertyValue $hasProfile
    $report | Add-Member -NotePropertyName tag -NotePropertyValue $Tag
    if ($hasProfile) {
        Copy-Item $profile $assets
        $report | Add-Member -NotePropertyName profile_sha256 -NotePropertyValue (Get-FileHash $profile).Hash
    } elseif ($report.promoted) { throw 'Accepted profile is missing' }
    $report | ConvertTo-Json -Depth 8 | Set-Content "$assets/training.json" -Encoding utf8
    $zip = "$assets/jellyfish-$Tag-windows-x64.zip"
    Compress-Archive -Path $package -DestinationPath $zip
    Expand-Archive -LiteralPath $zip -DestinationPath "$work/check"
    Remove-Item Env:JELLYFISH_TRAINING_DB
    Push-Location "$work/check/jellyfish"
    try {
        $test = & "./$engine" analyze --fen '7k/5Q2/6K1/8/8/8/8/8 w - - 0 1' --depth 2 --depth-only --no-book --json | ConvertFrom-Json
        if ($LASTEXITCODE -ne 0 -or $test.score -ne 29999) { throw 'Packaged engine failed the mate test' }
    } finally { Pop-Location }
    $checksums = Get-ChildItem $assets -File | ForEach-Object { "$((Get-FileHash $_.FullName).Hash)  $($_.Name)" }
    $checksums | Set-Content "$assets/SHA256SUMS.txt" -Encoding ascii
    $decision = if ($report.promoted) { 'The candidate passed validation and is included.' } else { 'The compatible baseline evaluation was retained.' }
    $match = $report.match
    @(
        "Windows x64 monthly build. Extract the ZIP and run uci.bat or rust-api/target/release/jellyfish-api.exe."
        ''
        "$($report.training_games) self-play games, $($report.positions) training positions."
        "Candidate versus baseline: $($match.wins) wins, $($match.draws) draws, $($match.losses) losses, $($match.unfinished) unfinished."
        $decision
    ) | Set-Content "$work/notes.md" -Encoding utf8
    New-Item -ItemType Directory -Path dist -Force | Out-Null
    if (Test-Path dist/assets) { throw 'dist/assets already exists. Use a clean checkout.' }
    Move-Item -LiteralPath $assets -Destination dist/assets
    Copy-Item "$work/notes.md" dist/notes.md
    Get-Content dist/notes.md
} finally {
    $env:JELLYFISH_TRAINING_DB = $priorDatabase
    $env:JELLYFISH_MEMORY_PATH = $priorMemory
    Pop-Location
    if (Test-Path -LiteralPath $work) { [IO.Directory]::Delete($work, $true) }
}
