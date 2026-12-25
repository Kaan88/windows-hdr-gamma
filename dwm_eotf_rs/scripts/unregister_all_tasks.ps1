$if_present = {INPUT_if_present}
$tasks = @(Get-ScheduledTask -TaskName "windows-hdr-gamma", "dwm_eotf_rs" -ErrorAction SilentlyContinue)
if (-not $tasks) {{
    if ($if_present) {{ exit 0 }}
    throw "No windows-hdr-gamma startup task is registered."
}}
$tasks | Unregister-ScheduledTask -Confirm:$false
