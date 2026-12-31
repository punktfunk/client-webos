//! `/proc/bus/input/devices`: one record per input node, blank-line separated — the one place the
//! kernel publishes a node's bus, its handlers and its `Uniq` (a pad's Bluetooth MAC, byte-reversed on
//! the CX: [`link_address`]) side by side.
//! Readable in the app jail; the pad-link keeper and the `DualSense` feedback routing both read it.

/// Every node's record.
pub(crate) fn records(devices: &str) -> impl Iterator<Item = &str> {
    devices.split("\n\n")
}

/// Whether the record's node is on Bluetooth (`I: Bus=0005`; USB is `0003`).
pub(crate) fn is_bluetooth(record: &str) -> bool {
    record.lines().any(|l| l.trim().starts_with("I: Bus=0005"))
}

/// The record's handler names (`H: Handlers=kbd event7 js0` → `kbd`, `event7`, `js0`).
pub(crate) fn handlers(record: &str) -> impl Iterator<Item = &str> {
    record
        .lines()
        .filter_map(|l| l.trim().strip_prefix("H: Handlers="))
        .flat_map(str::split_whitespace)
}

/// The record's vendor and product (`I: Bus=0005 Vendor=045e Product=0b22 Version=0101`).
pub(crate) fn ids(record: &str) -> Option<(u16, u16)> {
    let line = record.lines().find_map(|l| l.trim().strip_prefix("I: "))?;
    let field = |name: &str| {
        line.split_whitespace()
            .find_map(|f| f.strip_prefix(name))
            .and_then(|v| u16::from_str_radix(v, 16).ok())
    };
    Some((field("Vendor=")?, field("Product=")?))
}

/// The record's `P: Phys=` as the kernel spells it; `None` when absent or empty.
pub(crate) fn phys(record: &str) -> Option<&str> {
    record
        .lines()
        .find_map(|l| l.trim().strip_prefix("P: Phys="))
        .map(str::trim)
        .filter(|p| !p.is_empty())
}

/// The record's `U: Uniq=`, lowercased; `None` when absent or empty.
pub(crate) fn uniq(record: &str) -> Option<String> {
    record
        .lines()
        .find_map(|l| l.trim().strip_prefix("U: Uniq="))
        .map(|u| u.trim().to_ascii_lowercase())
        .filter(|u| !u.is_empty())
}

/// The address the TV's Bluetooth service knows the record's device by, lowercased. That is `Uniq`,
/// unless `Phys` is exactly its reverse: the CX (webOS 5.6) has the address there and `Uniq` reversed.
pub(crate) fn link_address(record: &str) -> Option<String> {
    let uniq = uniq(record)?;
    let reversed = uniq.rsplit(':').collect::<Vec<_>>().join(":");
    let phys = record.lines().find_map(|l| l.trim().strip_prefix("P: Phys="));
    let swapped = phys.is_some_and(|p| p.trim().eq_ignore_ascii_case(&reversed));
    Some(if swapped { reversed } else { uniq })
}

/// Whether the record's node has `BTN_SOUTH`, a gamepad's first button. `B: KEY=` lists 32-bit
/// words to a 32-bit process, highest first.
pub(crate) fn has_gamepad_buttons(record: &str) -> bool {
    const BTN_SOUTH: usize = 0x130;
    record
        .lines()
        .find_map(|l| l.trim().strip_prefix("B: KEY="))
        .and_then(|keys| keys.split_whitespace().rev().nth(BTN_SOUTH / 32))
        .and_then(|word| u32::from_str_radix(word, 16).ok())
        .is_some_and(|word| word & (1 << (BTN_SOUTH % 32)) != 0)
}
