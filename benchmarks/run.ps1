param(
    [Parameter(Mandatory, Position=0)]
    [ValidateSet('hybrid','micro','inference','compare','ollama','lan','network','network-model','summary')]
    [string]$Benchmark,
    [Parameter(ValueFromRemainingArguments)]
    [string[]]$Options
)
$scripts = @{
    hybrid='hybrid/run.mjs'; micro='distributed/micro.mjs'; inference='distributed/server.mjs'; compare='distributed/compare.mjs'
    ollama='distributed/ollama.mjs'; lan='network/probe-lan.mjs'; network='network/run.mjs'
    'network-model'='network/model.mjs'; summary='analyze.mjs'
}
& node (Join-Path $PSScriptRoot $scripts[$Benchmark]) @Options
exit $LASTEXITCODE
