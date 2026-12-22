$ErrorActionPreference = 'Stop'
# The lib test executable carries no Windows application manifest, so
# the dialog dependencies fail to load comctl32 v6 at start-up
# (STATUS_ENTRYPOINT_NOT_FOUND, 0xc0000139). `cargo test` cannot add
# the manifest to only that binary, so link it with `cargo rustc`
# (rustc args apply to this one target) and run the executable.
$dependency = "/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
# Ask cargo where it put the executable: newer cargo no longer places it in
# target/debug/deps. Diagnostics stay on stderr, stdout carries the artifacts.
$messages = cargo rustc --locked -p cle-console --lib --profile test --message-format=json-render-diagnostics -- -C link-arg=/MANIFEST:EMBED -C "link-arg=$dependency"
if ($LASTEXITCODE -ne 0) { throw 'Could not build the lib test executable' }
$exe = $messages | Where-Object { $_ -like '{*"reason":"compiler-artifact"*"executable":"*' } |
  ForEach-Object { $_ | ConvertFrom-Json } |
  Where-Object { $_.profile.test -and $_.executable } |
  Select-Object -Last 1 -ExpandProperty executable
if (-not $exe -or -not (Test-Path $exe)) { throw "Lib test executable was not produced (cargo reported: $exe)" }
Write-Host "Running $exe"
$env:CLE_CONSOLE_DATA_DIR = Join-Path $env:RUNNER_TEMP ("workbuddy-management-repair-" + [guid]::NewGuid())
$env:WORKBUDDY_STORAGE_SMOKE_DIR = $env:CLE_CONSOLE_DATA_DIR
& $exe isolated_workbuddy_import_export_roundtrip --ignored --test-threads=1
if ($LASTEXITCODE -ne 0) { throw 'WorkBuddy backup regression failed' }
foreach ($filter in 'workbuddy', 'modules::credential_store::tests', 'modules::account_singleflight::tests') {
  & $exe $filter --test-threads=1
  if ($LASTEXITCODE -ne 0) { throw "Tests failed: $filter" }
}
Remove-Item Env:CLE_CONSOLE_DATA_DIR, Env:WORKBUDDY_STORAGE_SMOKE_DIR
foreach ($filter in 'modules::subscription_proxy::tests', 'app_updates::tests', 'modules::aws_quick::tests', 'modules::multi_model_api::tests::aws_quick', 'modules::windows_job::imp::tests') {
  & $exe $filter --test-threads=1
  if ($LASTEXITCODE -ne 0) { throw "Tests failed: $filter" }
}
