# Milestone 0 spike: can Windows pin a TCP connection to a chosen network adapter?
# Tests two mechanisms per adapter:
#   A) bind the socket to the adapter's source IP
#   B) set IP_UNICAST_IF (option 31) to the adapter's interface index, socket left unbound
# A connection pinned to an adapter with no internet route must FAIL; if it succeeds,
# Windows sent it out another adapter (a "leak") and that mechanism can't be trusted.
param(
    [string]$HostName = 'speed.cloudflare.com',
    [int]$DownloadBytes = 20000000,
    [int]$TimeoutMs = 5000
)

$ErrorActionPreference = 'Stop'
$IP_UNICAST_IF = [Net.Sockets.SocketOptionName]31

function Invoke-PinnedRequest {
    param([string]$Path, [string]$BindIp, [int]$UnicastIfIndex = 0)
    $target = [Net.Dns]::GetHostAddresses($HostName) |
        Where-Object { $_.AddressFamily -eq 'InterNetwork' } | Select-Object -First 1
    $sock = New-Object Net.Sockets.Socket('InterNetwork', 'Stream', 'Tcp')
    try {
        if ($BindIp) { $sock.Bind((New-Object Net.IPEndPoint([Net.IPAddress]::Parse($BindIp), 0))) }
        if ($UnicastIfIndex) {
            # IPv4 IP_UNICAST_IF takes the interface index in network byte order
            $val = [Net.IPAddress]::HostToNetworkOrder([int]$UnicastIfIndex)
            $sock.SetSocketOption([Net.Sockets.SocketOptionLevel]::IP, $IP_UNICAST_IF, $val)
        }
        $ar = $sock.BeginConnect($target, 443, $null, $null)
        if (-not $ar.AsyncWaitHandle.WaitOne($TimeoutMs)) { throw "connect timed out" }
        $sock.EndConnect($ar)
        $local = $sock.LocalEndPoint.ToString()
        $ns = New-Object Net.Sockets.NetworkStream($sock, $true)
        $ssl = New-Object Net.Security.SslStream($ns, $false)
        $ssl.AuthenticateAsClient($HostName, $null, [Security.Authentication.SslProtocols]::Tls12, $false)
        $req = "GET $Path HTTP/1.1`r`nHost: $HostName`r`nUser-Agent: dm-spike`r`nConnection: close`r`n`r`n"
        $b = [Text.Encoding]::ASCII.GetBytes($req); $ssl.Write($b, 0, $b.Length)
        $buf = New-Object byte[] 65536; $total = 0; $head = New-Object IO.MemoryStream
        $sw = [Diagnostics.Stopwatch]::StartNew(); $ttfb = $null
        while (($n = $ssl.Read($buf, 0, $buf.Length)) -gt 0) {
            if ($null -eq $ttfb) { $ttfb = $sw.ElapsedMilliseconds }
            $total += $n
            if ($head.Length -lt 4096) { $head.Write($buf, 0, [Math]::Min($n, 4096)) }
        }
        $sw.Stop()
        [pscustomobject]@{
            Ok = $true; Local = $local; Bytes = $total; TtfbMs = $ttfb; Ms = $sw.ElapsedMilliseconds
            Mbps = if ($sw.ElapsedMilliseconds) { [Math]::Round($total * 8 / $sw.ElapsedMilliseconds / 1000, 1) } else { 0 }
            Head = [Text.Encoding]::ASCII.GetString($head.ToArray())
        }
    } catch {
        [pscustomobject]@{ Ok = $false; Error = $_.Exception.InnerException.Message + ' ' + $_.Exception.Message }
    } finally { $sock.Dispose() }
}

function Get-PublicIp($r) { if ($r.Ok -and $r.Head -match 'ip=([^\r\n]+)') { $Matches[1] } }

$adapters = Get-NetIPAddress -AddressFamily IPv4 |
    Where-Object { $_.InterfaceAlias -notlike 'Loopback*' } |
    ForEach-Object {
        $up = (Get-NetAdapter -InterfaceIndex $_.InterfaceIndex -ErrorAction SilentlyContinue).Status
        $gw = Get-NetRoute -DestinationPrefix 0.0.0.0/0 -InterfaceIndex $_.InterfaceIndex -ErrorAction SilentlyContinue
        [pscustomobject]@{ Alias = $_.InterfaceAlias; Index = $_.InterfaceIndex; Ip = $_.IPAddress
                           Status = $up; HasDefaultRoute = [bool]$gw }
    } | Where-Object { $_.Status -eq 'Up' -and $_.Ip -notlike '169.254.*' }

"== Adapters under test =="
$adapters | Format-Table -AutoSize | Out-String

$results = foreach ($a in $adapters) {
    $byIp = Invoke-PinnedRequest -Path '/cdn-cgi/trace' -BindIp $a.Ip
    $byIf = Invoke-PinnedRequest -Path '/cdn-cgi/trace' -UnicastIfIndex $a.Index
    [pscustomobject]@{
        Adapter = $a.Alias; Internet = $a.HasDefaultRoute
        BindIp = if ($byIp.Ok) { "connected via $($byIp.Local), public $(Get-PublicIp $byIp)" } else { "failed: $($byIp.Error.Trim())" }
        UnicastIf = if ($byIf.Ok) { "connected via $($byIf.Local), public $(Get-PublicIp $byIf)" } else { "failed: $($byIf.Error.Trim())" }
        Verdict = if ($a.HasDefaultRoute) {
            if ($byIp.Ok -and $byIf.Ok) { 'PASS (pinned + reachable)' } else { 'FAIL (should reach internet)' }
        } else {
            if (-not $byIp.Ok -and -not $byIf.Ok) { 'PASS (no leak)' }
            elseif ($byIp.Ok -and $byIf.Ok) { 'LEAK (both mechanisms)' }
            elseif ($byIp.Ok) { 'LEAK via source-IP bind' } else { 'LEAK via IP_UNICAST_IF' }
        }
    }
}
"== Pinning results =="
$results | Format-List | Out-String

"== Throughput + adapter counter check (download $([Math]::Round($DownloadBytes/1MB,1)) MiB) =="
foreach ($a in $adapters | Where-Object HasDefaultRoute) {
    $before = Get-NetAdapterStatistics -Name $a.Alias
    $dl = Invoke-PinnedRequest -Path "/__down?bytes=$DownloadBytes" -BindIp $a.Ip -UnicastIfIndex $a.Index
    $after = Get-NetAdapterStatistics -Name $a.Alias
    $delta = $after.ReceivedBytes - $before.ReceivedBytes
    if ($dl.Ok) {
        "{0}: {1:N0} bytes in {2} ms, TTFB {3} ms, {4} Mbit/s; adapter counter rose {5:N0} bytes ({6:P0} of payload)" -f `
            $a.Alias, $dl.Bytes, $dl.Ms, $dl.TtfbMs, $dl.Mbps, $delta, ($delta / [double]$dl.Bytes)
    } else { "{0}: download failed: {1}" -f $a.Alias, $dl.Error }
}
