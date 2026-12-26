# Scans for Wi-Fi access points with the Windows WinRT Wi-Fi API and prints one
# line per access point heard:
#
#   wifi|BSSID|SSID|RSSI_dBm|CENTER_FREQUENCY_kHz|SIGNAL_BARS|MS
#
# MS is when that scan finished, in milliseconds after the script started.
# With -Seconds N it scans again and again for N seconds (a scan takes about
# 2 s), so each access point gives a series of levels -- what the Wi-Fi
# sensing needs. Without it, one scan. On error, a single "error|..." line. Passive: it lists beacons the adapter heard and
# never connects. `netsh wlan show networks mode=bssid` omits addresses and
# signal levels on recent Windows builds, which is why this uses WinRT.
# Windows asks for location access the first time (Settings > Privacy &
# security > Location > "Let desktop apps access your location").
param([double]$Seconds = 0)
$ErrorActionPreference = "Stop"
$clock = [Diagnostics.Stopwatch]::StartNew()
try {
    Add-Type -AssemblyName System.Runtime.WindowsRuntime
    $asTask = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
        $_.Name -eq "AsTask" -and $_.GetParameters().Count -eq 1 -and
        $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1' })[0]
    $asTaskAction = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
        $_.Name -eq "AsTask" -and $_.GetParameters().Count -eq 1 -and
        $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncAction' })[0]
    function Await($op, [Type]$t) {
        $task = $asTask.MakeGenericMethod($t).Invoke($null, @($op))
        $task.Wait(-1) | Out-Null
        $task.Result
    }
    function AwaitAction($op) {
        $task = $asTaskAction.Invoke($null, @($op))
        $task.Wait(-1) | Out-Null
    }
    [Windows.Devices.WiFi.WiFiAdapter, Windows.Devices.WiFi, ContentType = WindowsRuntime] | Out-Null
    $access = Await ([Windows.Devices.WiFi.WiFiAdapter]::RequestAccessAsync()) ([Windows.Devices.WiFi.WiFiAccessStatus])
    if ("$access" -ne "Allowed") {
        "error|Wi-Fi scanning not allowed ($access): turn on location access for desktop apps"
        exit 0
    }
    $adapters = Await ([Windows.Devices.WiFi.WiFiAdapter]::FindAllAdaptersAsync()) ([System.Collections.Generic.IReadOnlyList[Windows.Devices.WiFi.WiFiAdapter]])
    if ($adapters.Count -eq 0) {
        "error|no Wi-Fi adapter"
        exit 0
    }
    do {
        foreach ($a in $adapters) {
            AwaitAction ($a.ScanAsync())
            $ms = $clock.ElapsedMilliseconds
            foreach ($n in $a.NetworkReport.AvailableNetworks) {
                $ssid = ($n.Ssid -replace '[|\r\n]', ' ')
                "wifi|$($n.Bssid)|$ssid|$($n.NetworkRssiInDecibelMilliwatts)|$($n.ChannelCenterFrequencyInKilohertz)|$($n.SignalBars)|$ms"
            }
        }
    } while ($clock.ElapsedMilliseconds -lt $Seconds * 1000)
} catch {
    "error|Wi-Fi scan failed: " + ($_.Exception.Message -replace '[|\r\n]', ' ')
}
