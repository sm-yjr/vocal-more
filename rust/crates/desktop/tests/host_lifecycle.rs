// SPDX-License-Identifier: GPL-3.0-only
//! AppKit panels require the process main thread, so this test has its own main.
fn main() {
    let data = tempfile::tempdir().expect("isolated host data");
    gpui_kit::application().run(move |cx| {
        cx.set_activation_policy(gpui_kit::ActivationPolicy::Accessory);
        gpui_kit::init(cx);
        let result = vocal_more_desktop::theme::install(cx)
            .and_then(|()| vocal_more_desktop::host::run_host_lifecycle_checks(cx, data.path()));
        drop(data);
        if let Err(error) = result {
            eprintln!("Host lifecycle acceptance failed: {error:#}");
            std::process::exit(1);
        }
        // The fixture closes its panel and waits for backend shutdown. End
        // the test process directly because it has no production quit loop.
        std::process::exit(0);
    });
    eprintln!("AppKit exited before running Host lifecycle acceptance");
    std::process::exit(1);
}
