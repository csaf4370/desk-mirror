use std::env;
use std::ffi::CString;
use std::ptr;
use std::slice;
use std::thread::sleep;
use std::time::{Duration, Instant};

use sdl2::event::Event;
use sdl2::keyboard::Keycode;

use x11::xlib;

fn get_root_image(
    display: *mut xlib::Display,
    root: xlib::Window,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
) -> Option<*mut xlib::XImage> {
    unsafe {
        // AllPlanes and ZPixmap to get raw pixel data in server format
        let img = xlib::XGetImage(
            display,
            root,
            x,
            y,
            w,
            h,
            xlib::XAllPlanes as u64,
            xlib::ZPixmap,
        );
        if img.is_null() { None } else { Some(img) }
    }
}

fn destroy_image(display: *mut xlib::Display, img: *mut xlib::XImage) {
    unsafe {
        if !img.is_null() {
            xlib::XDestroyImage(img);
        }
    }
}

fn ximage_to_rgba(_display: *mut xlib::Display, img: *mut xlib::XImage) -> Option<Vec<u8>> {
    unsafe {
        if img.is_null() {
            return None;
        }

        let width = (*img).width as usize;
        let height = (*img).height as usize;
        let bpp = (*img).bits_per_pixel as usize;
        let bytes_per_line = (*img).bytes_per_line as usize;

        let data = (*img).data as *const u8;
        if data.is_null() {
            return None;
        }

        // Cast masks to u32 (X11 uses c_ulong = u64 on x86_64)
        let red_mask = (*img).red_mask as u32;
        let green_mask = (*img).green_mask as u32;
        let blue_mask = (*img).blue_mask as u32;

        let r_shift = red_mask.trailing_zeros();
        let g_shift = green_mask.trailing_zeros();
        let b_shift = blue_mask.trailing_zeros();

        let mut out = vec![0u8; width * height * 4];

        for y in 0..height {
            let row = data.add(y * bytes_per_line);

            for x in 0..width {
                let pixel: u32 = match bpp {
                    32 => *(row.add(x * 4) as *const u32),
                    24 => {
                        let p = row.add(x * 3);
                        (*p as u32) | ((*p.add(1) as u32) << 8) | ((*p.add(2) as u32) << 16)
                    }
                    _ => return None,
                };

                let r = ((pixel & red_mask) >> r_shift) as u8;
                let g = ((pixel & green_mask) >> g_shift) as u8;
                let b = ((pixel & blue_mask) >> b_shift) as u8;

                let idx = (y * width + x) * 4;
                out[idx] = r;
                out[idx + 1] = g;
                out[idx + 2] = b;
                out[idx + 3] = 255;
            }
        }

        Some(out)
    }
}

fn main() -> Result<(), String> {
    // Simple CLI
    let args: Vec<String> = env::args().collect();

    // defaults
    let mut monitor_index: i32 = 1; // second monitor is index 1 in SDL displays
    let mut mirror = true;
    let mut target_fps: u32 = 15;

    // parse minimal args: --monitor N, --freeze, --fps N
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--monitor" => {
                if i + 1 < args.len() {
                    monitor_index = args[i + 1].parse().unwrap_or(monitor_index);
                    i += 1;
                }
            }
            "--freeze" => {
                mirror = false;
            }
            "--mirror" => {
                mirror = true;
            }
            "--fps" => {
                if i + 1 < args.len() {
                    target_fps = args[i + 1].parse().unwrap_or(target_fps);
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }

    // --- Open X Display ---
    let display_name = ptr::null(); // use default DISPLAY env
    unsafe {
        // XOpenDisplay expects a C string or null
    }
    let display = unsafe { xlib::XOpenDisplay(display_name) };
    if display.is_null() {
        return Err("Cannot open X display. Are you running under X11 and DISPLAY set?".into());
    }

    // root window
    let screen_num = unsafe { xlib::XDefaultScreen(display) };
    let root = unsafe { xlib::XRootWindow(display, screen_num) };

    // Initialize SDL2
    let sdl_ctx = sdl2::init().map_err(|e| format!("SDL init failed: {}", e))?;
    let video = sdl_ctx
        .video()
        .map_err(|e| format!("SDL video init failed: {}", e))?;

    let num_displays = video
        .num_video_displays()
        .map_err(|e| format!("SDL error enumerating displays: {}", e))?;
    println!(
        "SDL found {} display(s). Using monitor index {}",
        num_displays, monitor_index
    );

    if monitor_index < 0 || (monitor_index as i32) >= num_displays {
        eprintln!(
            "Requested monitor index {} out of range. Falling back to display 0.",
            monitor_index
        );
        monitor_index = 0;
    }

    // get the display bounds so we can create a fullscreen window at right size
    let bounds = video
        .display_bounds(monitor_index)
        .map_err(|e| format!("SDL get bounds error: {}", e))?;
    let w = bounds.width() as u32;
    let h = bounds.height() as u32;
    println!("Target monitor resolution: {}x{}", w, h);

    // Create fullscreen borderless window on that display
    // We request the window to be created on that display by providing the "display index" hint to SDL.
    // Many SDL2 builds respect the environment variable SDL_VIDEO_FULLSCREEN_DISPLAY.
    // Alternative: create a window and then set the window position to the display bounds origin.
    let window = video
        .window("Desk Mirror", w, h)
        .position(bounds.x as i32, bounds.y as i32)
        .fullscreen_desktop()
        .borderless()
        .build()
        .map_err(|e| format!("Failed to create window: {}", e))?;

    let mut canvas = window
        .into_canvas()
        .accelerated()
        .present_vsync()
        .build()
        .map_err(|e| format!("Failed to create canvas: {}", e))?;

    let texture_creator = canvas.texture_creator();
    // We'll create a dynamic texture in RGBA8888 format
    let mut texture = texture_creator
        .create_texture_streaming(sdl2::pixels::PixelFormatEnum::RGBA32, w, h)
        .map_err(|e| format!("Failed to create texture: {}", e))?;

    let mut event_pump = sdl_ctx
        .event_pump()
        .map_err(|e| format!("SDL event pump failed: {}", e))?;

    // initial capture (either once or start mirroring)
    let mut frozen_pixels: Option<Vec<u8>> = None;
    let mut running = true;
    let mut is_mirroring = mirror;

    let frame_duration = Duration::from_secs_f64(1.0 / (target_fps as f64).max(1.0));

    println!("Controls: Space toggles mirror/freeze, Esc quits.");

    while running {
        let frame_start = Instant::now();

        // handle events
        for evt in event_pump.poll_iter() {
            match evt {
                Event::Quit { .. } => {
                    running = false;
                }
                Event::KeyDown {
                    keycode: Some(Keycode::Escape),
                    ..
                } => {
                    running = false;
                }
                Event::KeyDown {
                    keycode: Some(Keycode::Space),
                    ..
                } => {
                    is_mirroring = !is_mirroring;
                    if !is_mirroring {
                        println!("Freezing frame");
                    } else {
                        println!("Resuming mirror");
                        // clear frozen buffer so next loop captures again
                        frozen_pixels = None;
                    }
                }
                _ => {}
            }
        }

        if is_mirroring {
            // capture each frame
            if let Some(img) = get_root_image(display, root, 0, 0, w, h) {
                if let Some(rgba) = ximage_to_rgba(display, img) {
                    // update texture
                    let pitch = (w * 4) as usize;
                    texture
                        .update(None, &rgba, pitch)
                        .map_err(|e| format!("Texture update error: {}", e))?;
                } else {
                    eprintln!("Failed to convert XImage to RGBA");
                }
                destroy_image(display, img);
            } else {
                eprintln!("Failed to capture X image");
            }
        } else {
            // freeze: capture once if not already captured
            if frozen_pixels.is_none() {
                if let Some(img) = get_root_image(display, root, 0, 0, w, h) {
                    if let Some(rgba) = ximage_to_rgba(display, img) {
                        frozen_pixels = Some(rgba);
                    } else {
                        eprintln!("Failed to convert XImage to RGBA (freeze capture)");
                    }
                    destroy_image(display, img);
                } else {
                    eprintln!("Failed to capture X image (freeze capture)");
                }
            }
            if let Some(ref rgba) = frozen_pixels {
                let pitch = (w * 4) as usize;
                texture
                    .update(None, rgba, pitch)
                    .map_err(|e| format!("Texture update error: {}", e))?;
            }
        }

        // render
        canvas.clear();
        canvas
            .copy(&texture, None, None)
            .map_err(|e| format!("Canvas copy failed: {}", e))?;
        canvas.present();

        // frame limiting
        let elapsed = frame_start.elapsed();
        if elapsed < frame_duration {
            sleep(frame_duration - elapsed);
        }
    }

    unsafe {
        xlib::XCloseDisplay(display);
    }

    Ok(())
}
