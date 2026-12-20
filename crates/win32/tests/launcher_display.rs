//! The launcher shows the settings in a window of its own (eframe's event loop, winit allows
//! one per program): asking for the display's refresh rate must not open the framework's.

use winit::event_loop::EventLoop;

#[test]
fn refresh_rate_asked_beside_another_event_loop() {
    let mut b = EventLoop::builder();
    #[cfg(windows)]
    winit::platform::windows::EventLoopBuilderExtWindows::with_any_thread(&mut b, true);
    #[cfg(target_os = "linux")]
    winit::platform::x11::EventLoopBuilderExtX11::with_any_thread(&mut b, true);
    // no display (a build machine): the launcher cannot run there either
    let Ok(_launcher) = b.build() else { return };
    assert_eq!(win32::platform::window::refresh_hz(), None);
}
