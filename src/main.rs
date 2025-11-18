use std::env;
use std::ptr;
use std::slice;
use std::thread::sleep;
use std::time::{Duration, Instant};

use sdl2::event::Event;
use sdl2::keyboard::Keycode;

use libc::{IPC_CREAT, IPC_RMID, c_void, shmat, shmctl, shmdt, shmget};
use x11::xlib;

// Link libXext for XShm symbols
#[link(name = "Xext")]
unsafe extern "C" {}

#[repr(C)]
#[derive(Debug)]
struct XShmSegmentInfo {
    shmseg: u64,
    shmid: i32,
    shmaddr: *mut u8,
    readOnly: i32,
    _pad1: [u8; 12],
}

// Manual XShm bindings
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

fn main() -> Result<(), String> {
    let args: Vec<String> = env::args().collect();
    let monitor_index: i32 = args
        .iter()
        .position(|x| x == "--monitor")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let mirror_mode = !args.contains(&"--freeze".to_string());
    let fps = args
        .iter()
        .position(|x| x == "--fps")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);

    unsafe {
        // X11 display
        let display = xlib::XOpenDisplay(ptr::null());
        if display.is_null() {
            return Err("Cannot open X display".into());
        }

        let screen_num = xlib::XDefaultScreen(display);
        let root = xlib::XRootWindow(display, screen_num);

        // SDL2 initialization (single)
        let sdl_context = sdl2::init().unwrap();
        let video = sdl_context.video().unwrap();
        let num_displays = video.num_video_displays().unwrap_or(1);
        let monitor_index = if monitor_index >= num_displays {
            0
        } else {
            monitor_index
        };
        let bounds = video.display_bounds(monitor_index).unwrap();
        let w = bounds.width() as u32;
        let h = bounds.height() as u32;

        // SDL2 window & canvas
        let window = video
            .window("DeskMirror", w, h)
            .position(bounds.x() as i32, bounds.y() as i32)
            .borderless()
            .build()
            .unwrap();

        let mut canvas = window
            .into_canvas()
            .accelerated()
            .present_vsync()
            .build()
            .unwrap();
        let texture_creator = canvas.texture_creator();
        let mut texture = texture_creator
            .create_texture_streaming(sdl2::pixels::PixelFormatEnum::ARGB8888, w, h)
            .unwrap();

        // SDL2 event pump
        let mut event_pump = sdl_context.event_pump().unwrap();

        // --- XShm setup ---
        let mut shm_info: XShmSegmentInfo = std::mem::zeroed();
        let shm_img = XShmCreateImage(
            display,
            xlib::XDefaultVisual(display, screen_num),
            xlib::XDefaultDepth(display, screen_num) as u32,
            xlib::ZPixmap,
            ptr::null_mut(),
            &mut shm_info,
            w,
            h,
        );
        if shm_img.is_null() {
            return Err("Failed to create XShm image".into());
        }

        shm_info.shmid = shmget(
            0,
            ((*shm_img).bytes_per_line * (*shm_img).height) as usize,
            IPC_CREAT | 0o600,
        );
        if shm_info.shmid < 0 {
            return Err("Failed to allocate shared memory".into());
        }

        shm_info.shmaddr = shmat(shm_info.shmid, ptr::null(), 0) as *mut u8;
        (*shm_img).data = shm_info.shmaddr as *mut i8;

        if XShmAttach(display, &mut shm_info) == 0 {
            return Err("XShmAttach failed".into());
        }

        let frame_duration = Duration::from_secs_f64(1.0 / fps as f64);
        let mut running = true;
        let mut mirror = mirror_mode;
        let mut frozen: Option<Vec<u8>> = None;

        println!("Press Space to toggle mirror/freeze, Esc to quit.");

        while running {
            let start = Instant::now();

            for evt in event_pump.poll_iter() {
                match evt {
                    Event::Quit { .. }
                    | Event::KeyDown {
                        keycode: Some(Keycode::Escape),
                        ..
                    } => running = false,
                    Event::KeyDown {
                        keycode: Some(Keycode::Space),
                        ..
                    } => {
                        mirror = !mirror;
                        println!("STATUS: {}", mirror);
                        if !mirror {
                            frozen = None;
                        }
                    }
                    _ => {}
                }
            }

            if mirror || frozen.is_none() {
                XShmGetImage(display, root, shm_img, 0, 0, xlib::XAllPlanes());
                let data_slice = slice::from_raw_parts(
                    (*shm_img).data as *const u8,
                    ((*shm_img).bytes_per_line * (*shm_img).height) as usize,
                );
                let buf = data_slice.to_vec();
                if !mirror {
                    frozen = Some(buf.clone());
                }
                texture
                    .update(None, &buf, (*shm_img).bytes_per_line as usize)
                    .unwrap();
            } else if let Some(ref frozen_buf) = frozen {
                texture
                    .update(None, frozen_buf, (*shm_img).bytes_per_line as usize)
                    .unwrap();
            }

            canvas.clear();
            canvas.copy(&texture, None, None).unwrap();
            canvas.present();

            let elapsed = start.elapsed();
            if elapsed < frame_duration {
                sleep(frame_duration - elapsed);
            }
        }

        // cleanup
        XShmDetach(display, &mut shm_info);
        shmdt(shm_info.shmaddr as *mut c_void);
        shmctl(shm_info.shmid, IPC_RMID, ptr::null_mut());
        xlib::XDestroyImage(shm_img);
        xlib::XCloseDisplay(display);
    }

    Ok(())
}
