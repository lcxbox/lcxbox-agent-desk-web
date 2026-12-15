# Virtual Display

LCXBOX Agent Desk can present a **virtual display** to the controlled device, useful for headless hosts or for dedicating a screen to the remote session.

## Enable a virtual display

1. On Windows, install and start the system service and install the IddCx driver. Installing the driver requires administrator rights.
2. Open `/system/virtual-display` in the service console. Confirm the driver is installed, then enable the virtual display and save. Recheck the driver status first if it is unknown.
3. To disconnect local physical displays temporarily, enable exclusive mode and set the countdown. It defaults to 5 seconds. Set it to 0 to skip the prompt. Physical displays detach only after remote control is granted. Releasing control or closing the session restores them.

Search for `adaptive_` in `/system/flags` to adjust the wait after a resize, the minimum pixel change and the interval between automatic virtual display adjustments. The interval does not limit manual changes.

See the [config.toml Reference](/config/config-toml#virtual-display-virtual-display) for the full field list.
