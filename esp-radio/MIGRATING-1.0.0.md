# Migration Guide from 1.0.0-beta.1 to {{currentVersion}}

## Wi-Fi

### `WifiController::new` returns `WifiError::InUse` while Wi-Fi is in use

While an ESP-NOW or sniffer instance from a dropped controller is alive, `WifiController::new`
returns `WifiError::InUse`. Drop the ESP-NOW and sniffer instances before you create a new
controller.

### `DisconnectReason::AlterativeChannelOccupied` is renamed to `AlternativeChannelOccupied`

Replace all uses of `DisconnectReason::AlterativeChannelOccupied` with
`DisconnectReason::AlternativeChannelOccupied`.

### `Interface` implements `xarxa-driver` 0.2

`wifi::Interface` implements the `xarxa-driver` 0.2 traits instead of the 0.1 traits. If you use
the interface with a network stack through `xarxa-driver`, use a stack version that depends on
`xarxa-driver` 0.2, for example `xarxa` 0.15.0.

### New defaults for the TX power, the queue sizes and the burst size

The defaults follow ESP-IDF. The maximum TX power comes from the PHY init data (20 dBm) instead of
5 dBm. `ControllerConfig` uses an `rx_queue_size` and a `tx_queue_size` of 32 instead of 5 and 3,
which uses more heap during transfers. `ESP_RADIO_CONFIG_WIFI_MAX_BURST_SIZE` is 0 instead of 3.

To keep the previous behavior, set the previous values. The `ControllerConfig` queue setters and
`WifiController::set_max_tx_power` require the `unstable` feature:

```rust
let config = ControllerConfig::default()
    .with_rx_queue_size(5)
    .with_tx_queue_size(3);
let mut controller = WifiController::new(peripherals.WIFI, config)?;
// After Wi-Fi starts. The unit is 0.25 dBm, so 20 is 5 dBm.
controller.set_max_tx_power(20)?;
```

Set `ESP_RADIO_CONFIG_WIFI_MAX_BURST_SIZE` to `3` in the `[env]` section of `.cargo/config.toml`.

## IEEE 802.15.4

### `ieee802154::Error` is renamed to `Ieee802154Error`

Replace `ieee802154::Error` with `ieee802154::Ieee802154Error`. The enum is `#[non_exhaustive]`, so
add a wildcard arm to `match` expressions. `Ieee802154::new` returns
`Result<Self, Ieee802154Error>`:

```diff
- let ieee802154 = Ieee802154::new(peripherals.IEEE802154);
+ let ieee802154 = Ieee802154::new(peripherals.IEEE802154)?;
```
