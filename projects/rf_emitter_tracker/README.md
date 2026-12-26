# RF emitter + lidar room tracker

A desktop app, written in IRIS, that lists the radio transmitters it can hear,
estimates where they are, and follows the people, pets and moving objects in a
room. It listens with this laptop's Wi-Fi and Bluetooth, an RTL-SDR dongle
(about $30) if one is plugged in, and other machines running `receiver.iris`.
A 3D lidar (over ROS 2) shows the room's shape, so a position can snap to a
real object. It only listens: it never connects to a device and never decodes
what a device sends.

## Running

```
iris run main.iris                      live: this laptop's radios, RTL-SDR, ROS 2 lidar and receivers
iris run main.iris -- --demo            a random simulated room (a new one on every run)
iris run main.iris -- --headless-snapshot out.png [--seconds 45] [--light]
iris run main.iris -- --headless-snapshot out.png --live --seconds 20
iris run receiver.iris -- --name "Receiver B" --x 4.5 --y 3 [--ble] [--sdr] [--once] [--print]
```

Run these from this folder; set `RF_TRACKER_TOOLS` to point at the `tools`
folder if you run them from somewhere else.

## What it does, and how far each part is proven

Evidence: **Verified** means it ran on this laptop with real radios.
**Simulated** means it is measured against the built-in simulator only.
**Tested** means unit tests with recorded or synthetic data.

| Part | Evidence | Limits |
|---|---|---|
| Wi-Fi access points: name, BSSID, channel, level | Verified (Windows 11, WinRT Wi-Fi API) | Access points only: Wi-Fi phones and laptops that are not access points are not listed. About one scan every 2.3–2.5 s. Weak access points drop out of some scans. Needs Windows location access for desktop apps. |
| Bluetooth LE advertisements | Tested; only the "Bluetooth is off" error path has run here | Only devices that advertise. Many phones change their address every few minutes, so one phone can appear as several entries. |
| RTL-SDR sweeps (`rtl_power`), signal detection, band names | Tested with synthetic sweeps; the demo runs simulated sweeps through the same parser | No dongle has been connected. The R820T tuner covers about 24 MHz–1.7 GHz, so 2.4/5 GHz Wi-Fi and microwave bands are outside it. Levels are relative dB, not dBm, so the SDR path-loss setting has to be calibrated by hand. |
| Position from 2+ receivers (least squares on path-loss distances) | Simulated: mean error about 1.0 m, worst 5.5 m over 100 fixes in 20 random rooms (1.6 m mean without snapping to lidar objects) | Signal level is a poor distance gauge: bodies, walls and multipath move it by several dB. Each receiver adds a reading; one receiver gives only a distance ring. A weak transmitter next door gets a distance of tens or hundreds of metres, so the table shows "far (> 40 m)". |
| Lidar objects, walls and large structures | Tested on synthetic clouds; ROS 2 PointCloud2 decoding Verified on a live ROS 2 loopback | No lidar has been connected. Walls and other structures too big to be one object are kept as tiles. A position can snap to a tile only when it fits the measured distances clearly better than a free-standing object does. |
| People, pets, moving objects (lidar) | Simulated: 13 of 13 people and 10 of 10 pets named correctly across 10 rooms | Named by height, footprint and movement: a person over 1 m tall that moves; a pet 0.12–0.9 m tall. A child or a large dog can be named wrongly. Anyone who never moves stays an "object". |
| Wi-Fi sensing: movement from disturbed radio links | Simulated, full app with estimated transmitter places: the strongest zone was within 1.5 m of a moving person or pet 70% of the time and within 2.5 m 86% of the time, with 15% ghost zones. Runs on real radios, but its accuracy has not been measured with real people. | Uses signal level only. Windows exposes no channel state information, so there are no breathing or gesture readings. It cannot tell a person from a pet. It sees only change since **Calibrate**, so calibrate with the room empty and still. With one laptop, each access point is one link; more receivers give more links and a finer picture. The `netsh` link level does not change, so it is not used. |
| Remote receivers over ROS 2 | Verified: `receiver.iris` published one real scan that the tracker received | Tested with this laptop playing both roles, so the received positions meant nothing physically. Both machines must share a network and `ROS_DOMAIN_ID`. Clocks need not agree. |
| GUI: map, spectrum, device table, room panel, controls | Verified headless (PNG snapshots). Unit tests cover layout, label placement, panning, zooming, map clicks, and clicks on buttons, toggles, tabs and table rows. | The desktop window has not been driven by hand. The window redraws about every 45 ms. Building one frame took about 2 ms here; the UI host's CPU rasterising, not measured, comes on top. |

## Setup

* **Wi-Fi:** Windows Settings → Privacy & security → Location: allow desktop apps,
  or the scan reports an access error. Continuous scanning can add Wi-Fi
  latency while the app runs.
* **Bluetooth:** turn Bluetooth on. The helper `tools/ble_scan.cs` is compiled on
  first use with the .NET Framework compiler that ships with Windows.
* **RTL-SDR:** install the rtl-sdr tools (`rtl_power.exe`). Use
  [Zadig](https://zadig.akeo.ie/) to give the dongle's "Bulk-In, Interface 0"
  the WinUSB driver. Put `rtl_power` on PATH or set `RTL_POWER`. Choose the
  range under Controls → RTL-SDR.
* **Lidar (3D, ROS 2):** run your lidar's ROS 2 driver (Livox, Ouster,
  Velodyne, …) so it publishes `sensor_msgs/PointCloud2` on `/points`, with
  x/y on the floor plane in metres. Set **Lidar height** to the sensor's height
  above the floor. IRIS's ROS 2 bridge (`iris_ros2.dll` at the repository
  root, or `IRIS_ROS2_LIB`) and the ROS 2 bin directory on PATH are needed.
  Verified with ROS 2 Humble.
* **More receivers:** on each extra machine run `receiver.iris` with its place
  on the map (`--x --y`, in metres). To match its radio to this laptop's, stand
  both at one spot and set `--offset` to the difference in level for one access
  point.

With one laptop and no second machine, walk it to two or three spots. At each
spot, click **Place laptop** and then **Record spot**: the spot keeps its
readings as a fixed receiver. This works for transmitters that stay put.

## Using it

* **Map:** drag to pan, use the wheel to zoom, and click a dot to select it.
  **Fit** shows the room. The selected transmitter shows its uncertainty and
  the distance circle from each receiver. Only links that show movement are
  drawn unless **Show every radio link** is on.
* **In the room:** people, pets and moving objects from the lidar, with how far
  the Wi-Fi sensing agrees with each. Wi-Fi zones that no lidar object
  explains are listed as "Wi-Fi only".
* **Export CSV** writes `rf_tracks.csv` and `rf_room.csv` to the current
  folder. They contain the names and addresses of nearby networks and
  devices, so check them before sharing.

## Files

| File | What it holds |
|---|---|
| `main.iris` | the window and its event loop |
| `view.iris` | widgets, map and spectrum drawing, label placement, mouse handling |
| `app.iris` | the app's state: scans, tracking, sensing, controls |
| `rf_sources.iris`, `tools/` | Wi-Fi and Bluetooth scanning helpers and their parsers |
| `sdr.iris` | `rtl_power` sweeps: parsing, signal finding, band names |
| `locate.iris` | path-loss distances, positions, tracks |
| `lidar.iris` | PointCloud2 decoding, height band, clustering into objects and structure tiles |
| `objects.iris` | following lidar objects; person, pet or object |
| `sensing.iris` | Wi-Fi link baselines, movement, the sensing image and zones |
| `ros_link.iris` | ROS 2: the lidar in, receivers' readings in and out |
| `receiver.iris` | the remote receiver program |
| `sim.iris` | the random simulated room used by demo mode and the tests |
| `scanner.iris` | running scans in the background |

## Tests

```
iris test <file>.iris                                  # each module, natively
```

There are 53 tests across 12 modules, and every one asserts its results. All
pass natively, and all pass on the interpreter (`IRIS_FORCE_INTERP=1`, run
through a generated `main`) with the same numbers. With `IRIS_LEAK_CHECK=1`,
`objects`, `locate`, `sensing` and `receiver` exit cleanly with no leaks
reported; the other modules were not run with the leak check.
