fn main() -> Result<(), Box<dyn std::error::Error>> {
    for d in reachly_capture_win::display::enumerate_displays()? {
        println!(
            "{} {}x{} primary={} virtual={} luid={:#x}",
            d.name, d.width, d.height, d.is_primary, d.is_virtual, d.adapter_luid
        );
    }
    Ok(())
}
