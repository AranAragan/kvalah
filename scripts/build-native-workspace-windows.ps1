param(
    [string[]]$RemapRoot = @(),
    [string]$ServiceTarget,
    [string]$UiTarget
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$rust = Join-Path $repo 'rust'
$cache = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$roots = @($repo, $cache) + $RemapRoot
if ($env:USERPROFILE) { $roots += $env:USERPROFILE }
if ($env:TEMP) { $roots += $env:TEMP }
$roots = $roots | Select-Object -Unique | Sort-Object -Property Length
$flags = foreach ($root in $roots) {
    $absolute = [IO.Path]::GetFullPath($root)
    "--remap-path-prefix=$($absolute.Replace('\','/'))=/kvalah-build"
    "--remap-path-prefix=$absolute=/kvalah-build"
}
$previousFlags = $env:CARGO_ENCODED_RUSTFLAGS
$previousTarget = $env:CARGO_TARGET_DIR
$resourceRoot = if ($ServiceTarget) { [IO.Path]::GetFullPath($ServiceTarget) }
    elseif ($previousTarget) { [IO.Path]::GetFullPath($previousTarget) }
    else { Join-Path $rust 'target' }
$metadata = Join-Path $resourceRoot 'release/kvalah-workspace-version.res'
New-Item -ItemType Directory -Force -Path (Split-Path -Parent $metadata) | Out-Null
& (Get-Command rc.exe -ErrorAction Stop).Source /nologo /fo $metadata (Join-Path $PSScriptRoot 'native-workspace-version.rc')
if ($LASTEXITCODE) { throw 'Windows version resource compilation failed' }
$releaseLink = @('-Clink-arg=/DEBUG:NONE', "-Clink-arg=$metadata")
try {
    $privacyFlags = @('-Cdebuginfo=0', '-Clink-arg=/PDBALTPATH:%_PDB%')
    $env:CARGO_ENCODED_RUSTFLAGS = ((@($previousFlags) + @($flags) + $privacyFlags) | Where-Object { $_ }) -join [char]31
    if ($ServiceTarget) { $env:CARGO_TARGET_DIR = [IO.Path]::GetFullPath($ServiceTarget) }
    # Registry assembly and the installed compiler's NATVIS inputs can carry
    # host paths in the linker PDB. The portable candidate ships no PDB.
    cargo +1.100.1 rustc --locked --release --manifest-path (Join-Path $rust 'Cargo.toml') -p kvalah-desktop --bin kvalah-desktop -- @releaseLink
    if ($LASTEXITCODE) { exit $LASTEXITCODE }
    $env:CARGO_TARGET_DIR = if ($UiTarget) { [IO.Path]::GetFullPath($UiTarget) } else { $previousTarget }
    cargo +1.100.1 rustc --locked --release --manifest-path (Join-Path $rust 'ui/Cargo.toml') --bin kvalah-workspace -- @releaseLink
    exit $LASTEXITCODE
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previousFlags
    $env:CARGO_TARGET_DIR = $previousTarget
}
