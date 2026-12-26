// Listens for Bluetooth LE advertisements for N seconds (first argument,
// default 4) and prints one line per device heard:
//
//   ble|ADDRESS|NAME|RSSI_dBm (strongest heard)|TX_POWER_dBm or blank|ADVERTS
//
// then "status|<watcher status>", or a single "error|..." line. Passive: it
// records that a device advertised and how strongly; it never connects or
// reads data. Built by ble_scan.ps1 with the .NET Framework compiler that ships
// with Windows, against the system's WinRT metadata.
using System;
using System.Collections.Generic;
using System.Threading;
using Windows.Devices.Bluetooth.Advertisement;

static class BleScan {
    class Seen { public string Name = ""; public short Rssi = -999; public string Tx = ""; public int Count; }

    static string Clean(string s) {
        return s.Replace("|", " ").Replace("\r", " ").Replace("\n", " ");
    }

    static int Main(string[] args) {
        int seconds = 4;
        if (args.Length > 0) int.TryParse(args[0], out seconds);
        var seen = new Dictionary<ulong, Seen>();
        var watcher = new BluetoothLEAdvertisementWatcher();
        watcher.ScanningMode = BluetoothLEScanningMode.Active;
        watcher.Received += (s, e) => {
            lock (seen) {
                Seen d;
                if (!seen.TryGetValue(e.BluetoothAddress, out d)) { d = new Seen(); seen[e.BluetoothAddress] = d; }
                d.Count++;
                if (e.RawSignalStrengthInDBm > d.Rssi) d.Rssi = e.RawSignalStrengthInDBm;
                var name = e.Advertisement.LocalName;
                if (!String.IsNullOrEmpty(name)) d.Name = Clean(name);
                if (e.TransmitPowerLevelInDBm.HasValue) d.Tx = e.TransmitPowerLevelInDBm.Value.ToString();
            }
        };
        try {
            watcher.Start();
        } catch (Exception ex) {
            // 0x800710DF "device is not ready" is what a switched-off radio gives.
            Console.WriteLine("error|Bluetooth unavailable (is it switched on?): " + Clean(ex.Message));
            return 0;
        }
        Thread.Sleep(Math.Max(1, Math.Min(seconds, 60)) * 1000);
        watcher.Stop();
        lock (seen) {
            foreach (var kv in seen) {
                var a = kv.Key.ToString("x12");
                var addr = a.Substring(0, 2) + ":" + a.Substring(2, 2) + ":" + a.Substring(4, 2) + ":" +
                           a.Substring(6, 2) + ":" + a.Substring(8, 2) + ":" + a.Substring(10, 2);
                var d = kv.Value;
                Console.WriteLine("ble|" + addr + "|" + d.Name + "|" + d.Rssi + "|" + d.Tx + "|" + d.Count);
            }
        }
        Console.WriteLine("status|" + watcher.Status);
        return 0;
    }
}
