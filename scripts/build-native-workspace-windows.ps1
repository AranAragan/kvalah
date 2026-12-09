param(
    [string[]]$RemapRoot = @(),
    [string]$ServiceTarget,
    [string]$UiTarget
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$rust = Join-Path $repo 'rust'
$cache = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$roots = if ($RemapRoot.Count) { $RemapRoot } else { @($repo, $cache) }
$flags = foreach ($root in $roots) {
    $absolute = [IO.Path]::GetFullPath($root)
    "--remap-path-prefix=$($absolute.Replace('\','/'))=/kvalah-build"
    "--remap-path-prefix=$absolute=/kvalah-build"
}
$previousFlags = $env:CARGO_ENCODED_RUSTFLAGS
$previousTarget = $env:CARGO_TARGET_DIR
try {
    $env:CARGO_ENCODED_RUSTFLAGS = ((@($previousFlags) + @($flags)) | Where-Object { $_ }) -join [char]31
    if ($ServiceTarget) { $env:CARGO_TARGET_DIR = [IO.Path]::GetFullPath($ServiceTarget) }
    cargo +1.100.1 build --locked --release --manifest-path (Join-Path $rust 'Cargo.toml') -p kvalah-desktop --bin kvalah-desktop
    if ($LASTEXITCODE) { exit $LASTEXITCODE }
    $env:CARGO_TARGET_DIR = if ($UiTarget) { [IO.Path]::GetFullPath($UiTarget) } else { $previousTarget }
    cargo +1.100.1 build --locked --release --manifest-path (Join-Path $rust 'ui/Cargo.toml')
    exit $LASTEXITCODE
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previousFlags
    $env:CARGO_TARGET_DIR = $previousTarget
}
