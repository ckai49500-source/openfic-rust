# 一键构建环境（只打印命令拼装示例，不写全局配置、不改注册表）。
# 用法：先手动 subst 与 env，再粘贴下面拼好的 cargo 命令。
$ErrorActionPreference = 'Stop'

$repo = 'D:/小说阅读器/OpenFic（Rust）'
$venv = Join-Path $repo '.venv-p2ref'
$protoc = 'P:\Lib\site-packages\protoc\data\bin\protoc.exe'
$protocInclude = 'P:\Lib\site-packages\protoc\data\include'
$archiveDir = Join-Path $repo '.tmp\sherpa-archives'
$testPython = if ($env:OPENFIC_TEST_PYTHON) { $env:OPENFIC_TEST_PYTHON } else { 'python3' }  # 默认 python3；桌面 runtime 路径请在调用前设好 $env:OPENFIC_TEST_PYTHON

Write-Host "1) subst P: '$venv'   # 若已 subst 则跳过"
Write-Host "2) `$env:PROTOC = '$protoc'"
Write-Host "3) `$env:PROTOC_INCLUDE = '$protocInclude'"
Write-Host "4) `$env:SHERPA_ONNX_ARCHIVE_DIR = '$archiveDir'"
Write-Host "5) `$env:OPENFIC_TEST_PYTHON = '$testPython'"
Write-Host "6) cargo --config 'source.crates-io.replace-with=`"rsproxy`"' --config 'source.rsproxy.registry=`"sparse+https://rsproxy.cn/index/`"' test --manifest-path '$repo/Cargo.toml' -p openfic-sandbox -p openfic-ipc -p openfic-sidecar"
