$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)
$request = ConvertFrom-Json -InputObject $env:AIONUI_BACKGROUND_SCHEDULE
$selector = $request.selector
$selected = @(Get-ScheduledTask | Where-Object {
    $uri = $_.TaskPath + $_.TaskName
    $exact = $selector.tasks -contains $uri
    $filtered = ($selector.folder -or $selector.namePrefix) -and
        ((-not $selector.folder) -or $_.TaskPath.TrimEnd('\') -eq $selector.folder.TrimEnd('\')) -and
        ((-not $selector.namePrefix) -or $_.TaskName.StartsWith($selector.namePrefix, [StringComparison]::OrdinalIgnoreCase))
    $exact -or $filtered
})
$found = @($selected | ForEach-Object { $_.TaskPath + $_.TaskName })
$missing = @($selector.tasks | Where-Object { $_ -and $found -notcontains $_ })
$running = @($selected | Where-Object { $_.State -eq 'Running' }).Count -gt 0
if ($request.action -and ($missing.Count -gt 0 -or $selected.Count -eq 0)) {
    throw 'One or more bound scheduled tasks are missing'
}
if ($request.action -eq 'runNow' -and $running) {
    ConvertTo-Json -Compress -InputObject @{alreadyRunning=$true}
    exit 0
}
function Format-Time($value) {
    if ($value -and $value.Year -gt 2000) { return $value.ToUniversalTime().ToString('o') }
    return $null
}
$snapshots = @(foreach ($task in $selected) {
    $info = Get-ScheduledTaskInfo -InputObject $task
    [ordered]@{uri=$task.TaskPath+$task.TaskName; state=[string]$task.State;
        lastRunAt=Format-Time $info.LastRunTime; nextRunAt=Format-Time $info.NextRunTime; lastTaskResult=$info.LastTaskResult}
})
$applied = @()
if ($request.action) {
    foreach ($task in $selected) {
        try {
            switch ($request.action) {
                'runNow' { Start-ScheduledTask -InputObject $task }
                'pause' { $null = Disable-ScheduledTask -InputObject $task }
                'resume' { $null = Enable-ScheduledTask -InputObject $task }
            }
            $applied += $task.TaskPath + $task.TaskName
        } catch {
            throw ("Failed at {0}{1}. Already applied [{2}]. {3}" -f $task.TaskPath, $task.TaskName, ($applied -join ', '), $_.Exception.Message)
        }
    }
}
ConvertTo-Json -Depth 5 -Compress -InputObject @{scheduledTasks=$snapshots; missing=$missing; running=$running; applied=$applied}
