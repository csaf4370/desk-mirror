mod freeze_lock;
use std::env;
use std::ptr;
use std::slice;
use std::thread::sleep;
use std::time::{Duration, Instant};

use sdl2::event::Event;
use sdl2::keyboard::Keycode;

use libc::{IPC_CREAT, IPC_RMID, c_void, shmat, shmctl, shmdt, shmget};
use sdl2::surface::Surface;
use x11::xlib;

// Link libXext for XShm symbols
#[link(name = "Xext")]
unsafe extern "C" {}

#[link(name = "Xfixes")]
unsafe extern "C" {}

unsafe fn draw_standard_cursor(
    frame: &mut [u8],
    frame_w: u32,
    frame_h: u32,
    display: *mut xlib::Display,
    root: xlib::Window,
    scale: u32,
) {
    let mut root_return = 0;
    let mut child_return = 0;
    let mut root_x = 0;
    let mut root_y = 0;
    let mut win_x = 0;
    let mut win_y = 0;
    let mut mask = 0;

    unsafe {
        xlib::XQueryPointer(
            display,
            root,
            &mut root_return,
            &mut child_return,
            &mut root_x,
            &mut root_y,
            &mut win_x,
            &mut win_y,
            &mut mask,
        )
    };

    let x = root_x as i32;
    let y = root_y as i32;

    // Simple red arrow: 20x20 triangle
    let size = 20 * scale as i32;

    for dy in 0..size {
        for dx in 0..=dy {
            let fx = x + dx;
            let fy = y + dy;
            if fx < 0 || fy < 0 || fx >= frame_w as i32 || fy >= frame_h as i32 {
                continue;
            }
            let idx = (fy as usize * frame_w as usize + fx as usize) * 4;
            frame[idx + 1] = 0; // R
            frame[idx + 2] = 255; // G
            frame[idx + 3] = 0; // B
        }
    }
}

#[repr(C)]
#[derive(Debug)]
struct XShmSegmentInfo {
    shmseg: u64,
    shmid: i32,
    shmaddr: *mut u8,
    read_only: i32,
    _pad1: [u8; 12],
}

// Manual XShm bindings (unsafe extern)
unsafe extern "C" {
    fn XShmCreateImage(
        dpy: *mut xlib::Display,
        visual: *mut xlib::Visual,
        depth: u32,
        format: i32,
        data: *mut i8,
        shminfo: *mut XShmSegmentInfo,
        width: u32,
        height: u32,
    ) -> *mut xlib::XImage;

    fn XShmAttach(dpy: *mut xlib::Display, shminfo: *mut XShmSegmentInfo) -> i32;
    fn XShmDetach(dpy: *mut xlib::Display, shminfo: *mut XShmSegmentInfo) -> i32;
    fn XShmGetImage(
        dpy: *mut xlib::Display,
        drawable: xlib::Drawable,
        image: *mut xlib::XImage,
        x: i32,
        y: i32,
        plane_mask: u64,
    ) -> i32;
}

fn update_indicator(canvas: &mut sdl2::render::Canvas<sdl2::video::Window>, is_mirroring: bool) {
    use sdl2::pixels::Color;
    if is_mirroring {
        canvas.set_draw_color(Color::RGB(200, 0, 0)); // red
    } else {
        canvas.set_draw_color(Color::RGB(180, 180, 180)); // grey
    }
    let _ = canvas.clear();
    let _ = canvas.present();
}

fn main() -> Result<(), String> {
    // CLI args: --monitor N (target monitor for mirror), --fps N, --freeze (start frozen)
    let args: Vec<String> = env::args().collect();
    if args.iter().position(|x| x == "--help").is_some() {
        println!(
            "Usage: --monitor N (target monitor for mirror), --fps N, --freeze (start frozen)"
        );
        return Ok(());
    }
    let monitor_index_arg: i32 = args
        .iter()
        .position(|x| x == "--monitor")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let start_mirror = !args.contains(&"--freeze".to_string());
    let fps: u32 = args
        .iter()
        .position(|x| x == "--fps")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);

    unsafe {
        // Open X display
        let display = xlib::XOpenDisplay(ptr::null());
        if display.is_null() {
            return Err("Cannot open X display. Are you running under X11?".into());
        }
        let screen_num = xlib::XDefaultScreen(display);
        let root = xlib::XRootWindow(display, screen_num);

        // SDL2 init (single context)
        let sdl_context = sdl2::init().map_err(|e| format!("SDL init failed: {}", e))?;
        let video = sdl_context
            .video()
            .map_err(|e| format!("SDL video failed: {}", e))?;

        // Target monitor for mirror window (defaults to 1)
        let num_displays = video.num_video_displays().unwrap_or(1);
        let target_monitor = if monitor_index_arg >= num_displays {
            0
        } else {
            monitor_index_arg
        };
        let target_bounds = video
            .display_bounds(target_monitor)
            .map_err(|e| format!("SDL display_bounds: {}", e))?;
        let target_w = target_bounds.width() as u32;
        let target_h = target_bounds.height() as u32;

        // Primary monitor (for indicator) - use display 0
        let primary_bounds = video
            .display_bounds(0)
            .map_err(|e| format!("SDL display_bounds primary: {}", e))?;
        let indicator_w = 120u32;
        let indicator_h = 36u32;
        let indicator_x = primary_bounds.x() + 20;
        let indicator_y = primary_bounds.y() + 20;
        let mut buf_tmp: Vec<u8>;
        // Create mirror window on target monitor
        let mirror_window = video
            .window("DeskMirror - Mirror", target_w, target_h)
            .position(target_bounds.x() as i32, target_bounds.y() as i32)
            .borderless()
            .build()
            .map_err(|e| format!("Failed to create mirror window: {}", e))?;

        let mut mirror_canvas = mirror_window
            .into_canvas()
            .accelerated()
            .present_vsync()
            .build()
            .map_err(|e| format!("Failed to create mirror canvas: {}", e))?;
        let texture_creator = mirror_canvas.texture_creator();
        let mut mirror_texture = texture_creator
            .create_texture_streaming(sdl2::pixels::PixelFormatEnum::ARGB8888, target_w, target_h)
            .map_err(|e| format!("Failed to create texture: {}", e))?;

        // Create small indicator window on primary monitor (always on top, borderless)
        let indicator_window = video
            .window("DeskMirror - Status", indicator_w, indicator_h)
            .position(indicator_x as i32, indicator_y as i32)
            .borderless()
            .build()
            .map_err(|e| format!("Failed to create indicator window: {}", e))?;

        let mut indicator_canvas = indicator_window
            .into_canvas()
            .present_vsync()
            .build()
            .map_err(|e| format!("Failed to create indicator canvas: {}", e))?;
        // optional: slightly transparent (may fail on some WMs)
        let _ = indicator_canvas.window_mut().set_opacity(0.85);

        // SDL2 event pump
        let mut event_pump = sdl_context
            .event_pump()
            .map_err(|e| format!("Failed to get event pump: {}", e))?;

        // --- XShm setup ---
        let mut shm_info: XShmSegmentInfo = std::mem::zeroed();
        let shm_img = XShmCreateImage(
            display,
            xlib::XDefaultVisual(display, screen_num),
            xlib::XDefaultDepth(display, screen_num) as u32,
            xlib::ZPixmap,
            ptr::null_mut(),
            &mut shm_info,
            target_w,
            target_h,
        );
        if shm_img.is_null() {
            return Err("XShmCreateImage failed".into());
        }

        // allocate shared memory
        let size = ((*shm_img).bytes_per_line as usize).saturating_mul((*shm_img).height as usize);
        shm_info.shmid = shmget(0, size, IPC_CREAT | 0o600);
        if shm_info.shmid < 0 {
            return Err("shmget failed".into());
        }

        shm_info.shmaddr = shmat(shm_info.shmid, ptr::null(), 0) as *mut u8;
        if shm_info.shmaddr.is_null() {
            // cleanup
            shmctl(shm_info.shmid, IPC_RMID, ptr::null_mut());
            return Err("shmat failed".into());
        }
        (*shm_img).data = shm_info.shmaddr as *mut i8;

        if XShmAttach(display, &mut shm_info) == 0 {
            // cleanup
            shmdt(shm_info.shmaddr as *mut c_void);
            shmctl(shm_info.shmid, IPC_RMID, ptr::null_mut());
            return Err("XShmAttach failed".into());
        }

        // timing and mode state
        let frame_duration = Duration::from_secs_f64(1.0 / (fps.max(1) as f64));
        let frame_duration_sleep = Duration::from_secs_f64(1.0);
        let mut running = true;
        let mut mirroring = start_mirror;
        let mut frozen_buf: Option<Vec<u8>> = None;
        let mut background_saved = false;

        // initial indicator draw
        update_indicator(&mut indicator_canvas, mirroring);

        println!("DeskMirror running — Space toggles mirror/freeze, Esc quits.");

        while running {
            let frame_start = Instant::now();

            // events
            for ev in event_pump.poll_iter() {
                match ev {
                    Event::Quit { .. } => running = false,
                    Event::KeyDown {
                        keycode: Some(Keycode::Escape),
                        ..
                    } => running = false,
                    Event::KeyDown {
                        keycode: Some(Keycode::Space),
                        ..
                    } => {
                        mirroring = !mirroring;
                        if !mirroring {
                            frozen_buf = None; // capture fresh frame when entering freeze mode
                        }
                        update_indicator(&mut indicator_canvas, mirroring);
                    }
                    _ => {}
                }
            }

            // capture/update
            if mirroring || frozen_buf.is_none() {
                // get image into shared memory (fast)
                let _r = XShmGetImage(display, root, shm_img, 0, 0, xlib::XAllPlanes());
                let bytes = ((*shm_img).bytes_per_line as usize) * ((*shm_img).height as usize);
                let data_slice = slice::from_raw_parts((*shm_img).data as *const u8, bytes);
                // copy into Rust Vec (SDL needs a contiguous buffer we own)
                let mut buf = data_slice.to_vec();

                // --- cursor overlay ---
                // Instead of blend_cursor_scaled_red:
                draw_standard_cursor(&mut buf, target_w, target_h, display, root, 2);

                mirror_texture
                    .update(None, &buf, (*shm_img).bytes_per_line as usize)
                    .unwrap();
                if !mirroring {
                    frozen_buf = Some(buf.clone());
                }
                mirror_texture
                    .update(None, &buf, (*shm_img).bytes_per_line as usize)
                    .map_err(|e| format!("Texture update failed: {}", e))?;
                background_saved = false;
            } else if let Some(ref buf) = frozen_buf {
                mirror_texture
                    .update(None, buf, (*shm_img).bytes_per_line as usize)
                    .map_err(|e| format!("Texture update failed: {}", e))?;

                // saving works, screensave setting not yet
                // if false {
                // Create SDL surface from existing frozen buffer
                let pitch = (*shm_img).bytes_per_line as u32;
                buf_tmp = buf.clone();

                let surface = Surface::from_data(
                    buf_tmp.as_mut_slice(),
                    target_w,
                    target_h,
                    pitch,
                    sdl2::pixels::PixelFormatEnum::RGB888,
                )?;

                if !background_saved {
                    freeze_lock::save_current_background_to_frozen_frame(&surface);
                    background_saved = true;
                }
                // }
            }

            // render mirror
            mirror_canvas.clear();
            mirror_canvas
                .copy(&mirror_texture, None, None)
                .map_err(|e| format!("Canvas copy failed: {}", e))?;
            mirror_canvas.present();

            // sleep to cap FPS
            let elapsed = frame_start.elapsed();
            if mirroring {
                if elapsed < frame_duration {
                    sleep(frame_duration - elapsed);
                }
            } else {
                if elapsed < frame_duration_sleep {
                    sleep(frame_duration_sleep - elapsed);
                }
            }
        }

        // cleanup XShm and shared memory
        let _ = XShmDetach(display, &mut shm_info);
        let _ = shmdt(shm_info.shmaddr as *mut c_void);
        let _ = shmctl(shm_info.shmid, IPC_RMID, ptr::null_mut());
        xlib::XDestroyImage(shm_img);
        xlib::XCloseDisplay(display);
    }

    Ok(())
}
