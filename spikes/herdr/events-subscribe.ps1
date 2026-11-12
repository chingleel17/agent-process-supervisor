param(
    [Parameter(Mandatory = $true)] [string] $PipeName,
    [Parameter(Mandatory = $true)] [string] $WorkspaceId,
    [Parameter(Mandatory = $true)] [string] $WorktreePath
)

if ($PipeName -notmatch '[\\/]sessions[\\/]aps-spike[\\/]herdr\.sock$') {
    throw '只允許連線至 aps-spike session。'
}

function Open-Subscription {
    param([string] $Id)

    $pipe = [System.IO.Pipes.NamedPipeClientStream]::new(
        '.', $PipeName, [System.IO.Pipes.PipeDirection]::InOut,
        [System.IO.Pipes.PipeOptions]::Asynchronous
    )
    $pipe.Connect(500)
    $writer = [System.IO.StreamWriter]::new($pipe, [System.Text.UTF8Encoding]::new($false))
    $writer.AutoFlush = $true
    $reader = [System.IO.StreamReader]::new($pipe, [System.Text.UTF8Encoding]::new($false))
    $request = @{ id = $Id; method = 'events.subscribe'; params = @{
        subscriptions = @(@{ type = 'tab.created' })
    } } | ConvertTo-Json -Compress -Depth 5
    $writer.WriteLine($request)
    [pscustomobject]@{ Pipe = $pipe; Reader = $reader; Writer = $writer; Request = $request }
}

$first = Open-Subscription 'sub_1'
try {
    "request=$($first.Request)"
    "ack=$($first.Reader.ReadLine())"
    & herdr --session aps-spike tab create --workspace $WorkspaceId --cwd $WorktreePath --label s5-online-1 --no-focus
    "event1=$($first.Reader.ReadLine())"
} finally {
    $first.Pipe.Dispose()
}

& herdr --session aps-spike tab create --workspace $WorkspaceId --cwd $WorktreePath --label s5-offline --no-focus
$second = Open-Subscription 'sub_2'
try {
    "request=$($second.Request)"
    "ack=$($second.Reader.ReadLine())"
    $pending = $second.Reader.ReadLineAsync()
    "replayed_within_500ms=$($pending.Wait(500))"
    & herdr --session aps-spike tab create --workspace $WorkspaceId --cwd $WorktreePath --label s5-online-2 --no-focus
    if ($pending.Wait(3000)) {
        "event2=$($pending.Result)"
    } else {
        'event2_timeout=true'
    }
    & herdr --session aps-spike api snapshot
} finally {
    $second.Pipe.Dispose()
}
