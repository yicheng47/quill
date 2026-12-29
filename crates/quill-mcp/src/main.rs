fn main() {
    let _ = quill_core::paths::build_identity_marker();

    // Accept `quill-mcp`, `quill-mcp mcp` (existing client config entries pass
    // `args: ["mcp"]` from the 1.x single-binary CLI), and read-only
    // `--print-build-identity` for packaging/isolation verification.
    let mut args = std::env::args().skip(1);
    if let Some(arg) = args.next() {
        if arg == "--print-build-identity" && args.next().is_none() {
            println!(
                "{}",
                serde_json::to_string(&quill_core::paths::ACTIVE_BUILD_IDENTITY)
                    .expect("serialize build identity")
            );
            return;
        }
        if arg != "mcp" || args.next().is_some() {
            eprintln!("usage: quill-mcp [mcp|--print-build-identity]");
            std::process::exit(2);
        }
    }
    quill_core::mcp_stdio_main();
}
