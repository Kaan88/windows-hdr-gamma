$if_present = {INPUT_if_present}
$task_path = "\" + $env:USERDOMAIN + "\" + $env:USERNAME + "\"
$tasks = @(Get-ScheduledTask -TaskName "windows-hdr-gamma", "dwm_eotf_rs" -TaskPath $task_path -ErrorAction SilentlyContinue)
if (-not $tasks) {{
    if ($if_present) {{ exit 0 }}
    throw "No windows-hdr-gamma startup task is registered for $task_path"
}}
$tasks | Unregister-ScheduledTask -Confirm:$false
