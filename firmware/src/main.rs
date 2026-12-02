use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::peripherals::Peripherals;
use esp_idf_svc::http::server::{self, EspHttpServer};
use esp_idf_svc::http::Method;
use esp_idf_svc::io::Write;
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::sys;
use esp_idf_svc::sys::camera;
use esp_idf_svc::wifi::{AuthMethod, BlockingWifi, ClientConfiguration, Configuration, EspWifi};

fn main() {
    // It is necessary to call this function once. Otherwise, some patches to the runtime
    // implemented by esp-idf-sys might not link properly. See https://github.com/esp-rs/esp-idf-template/issues/71
    esp_idf_svc::sys::link_patches();

    // Bind the log crate to the ESP Logging facilities
    esp_idf_svc::log::EspLogger::initialize_default();

    let peripherals = Peripherals::take().expect("could not take ESP32 peripherals");
    log::info!("ESP32 peripherals ready");

    let mut bus_config = sys::i2c_master_bus_config_t {
        i2c_port: 0,
        sda_io_num: sys::gpio_num_t_GPIO_NUM_8,
        scl_io_num: sys::gpio_num_t_GPIO_NUM_7,
        glitch_ignore_cnt: 7,
        ..Default::default()
    };
    bus_config.__bindgen_anon_1.clk_source = sys::soc_periph_i2c_clk_src_t_I2C_CLK_SRC_DEFAULT;
    bus_config.flags.set_enable_internal_pullup(1);

    let mut camera_bus = std::ptr::null_mut();
    sys::EspError::convert(unsafe { sys::i2c_new_master_bus(&bus_config, &mut camera_bus) })
        .expect("could not initialize camera I2C bus");

    let probe = sys::EspError::convert(unsafe { sys::i2c_master_probe(camera_bus, 0x24, 50) });
    probe.expect("CH32V003 did not respond");
    log::info!("CH32V003 at 0x24 {probe:?}");

    let ch32_config = sys::i2c_device_config_t {
        dev_addr_length: sys::i2c_addr_bit_len_t_I2C_ADDR_BIT_LEN_7,
        device_address: 0x24,
        scl_speed_hz: 100_000,
        ..Default::default()
    };

    let mut ch32 = std::ptr::null_mut();
    sys::EspError::convert(unsafe {
        sys::i2c_master_bus_add_device(camera_bus, &ch32_config, &mut ch32)
    })
    .expect("could not add CH32V003");

    for bytes in [[0x02_u8, 0xff], [0x03, 0x40]] {
        sys::EspError::convert(unsafe {
            sys::i2c_master_transmit(ch32, bytes.as_ptr(), bytes.len(), 50)
        })
        .expect("could not write CH32V003 register");

        log::info!("CH32V003 wrote {bytes:02x?}");
    }

    init_camera().expect("could not initialize OV5640");
    log::info!("Camera initialized");

    log_first_frame();

    let sys_loop = EspSystemEventLoop::take().expect("could not start system event loop");
    log::info!("ESP32 system event loop ready");

    let nvs = EspDefaultNvsPartition::take().expect("could not initialize NVS");
    log::info!("ESP32 NVS ready");

    let wifi = EspWifi::new(peripherals.modem, sys_loop.clone(), Some(nvs))
        .expect("could not initialize Wi-Fi");
    log::info!("ESP32 Wi-Fi driver ready");

    let mut wifi = BlockingWifi::wrap(wifi, sys_loop).expect("could not create blocking Wi-Fi");

    let config = Configuration::Client(ClientConfiguration {
        ssid: env!("WIFI_SSID")
            .try_into()
            .expect("Wi-Fi name is too long"),
        password: env!("WIFI_PASS")
            .try_into()
            .expect("Wi-Fi password is too long"),
        auth_method: AuthMethod::WPA2Personal,
        ..Default::default()
    });

    wifi.set_configuration(&config)
        .expect("could not set Wi-Fi configuration");
    log::info!("ESP32 Wi-Fi configured");

    wifi.start().expect("could not start Wi-Fi");
    log::info!("ESP32 Wi-Fi started");

    wifi.connect().expect("could not connect to Wi-Fi");
    log::info!("ESP32 Wi-Fi connected");

    wifi.wait_netif_up().expect("could not get an IP address");

    // let udp = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    // udp.set_broadcast(true).unwrap();
    //
    // for _ in 0..3 {
    //     for target in ["192.168.31.249:39000", "192.168.31.255:39000"] {
    //         let result = udp.send_to(b"esp32 probe", target);
    //         log::info!("UDP to {target} {result:?}");
    //     }
    //     std::thread::sleep(std::time::Duration::from_secs(1));
    // }

    let ip_info = wifi
        .wifi()
        .sta_netif()
        .get_ip_info()
        .expect("could not read IP information");

    log::info!("ESP32 IP address: {}", ip_info.ip);

    let mut server =
        EspHttpServer::new(&server::Configuration::default()).expect("could not start HTTP server");

    server
        .fn_handler("/health", Method::Get, |request| {
            let mut response =
                request.into_response(200, Some("OK"), &[("Content-Type", "text/plain")])?;

            response.write_all(b"ok\n")
        })
        .expect("could not register /health");

    server
        .fn_handler("/snapshot.jpg", Method::Get, |request| {
            let fb = unsafe { camera::esp_camera_fb_get() };

            if fb.is_null() {
                let mut response = request.into_response(
                    503,
                    Some("Service Unavailable"),
                    &[("Content-Type", "text/plain")],
                )?;
                return response.write_all(b"Could not capture a frame\n");
            }

            let frame = unsafe { &*fb };

            let result = if frame.format == camera::pixformat_t_PIXFORMAT_JPEG
                && !frame.buf.is_null()
                && frame.len > 0
            {
                let jpeg = unsafe { std::slice::from_raw_parts(frame.buf, frame.len) };

                request
                    .into_response(
                        200,
                        Some("OK"),
                        &[
                            ("Content-Type", "image/jpeg"),
                            ("Cache-Control", "no-store"),
                        ],
                    )
                    .and_then(|mut response| response.write_all(jpeg))
            } else {
                request
                    .into_response(
                        500,
                        Some("Internal Server Error"),
                        &[("Content-Type", "text/plain")],
                    )
                    .and_then(|mut response| response.write_all(b"Invalid JPEG frame\n"))
            };

            unsafe { camera::esp_camera_fb_return(fb) };
            result
        })
        .expect("could not register /snapshot.jpg");

    let mut stream_server = EspHttpServer::new(&server::Configuration {
        http_port: 81,
        ctrl_port: 32769,
        ..Default::default()
    })
    .expect("could not start stream server");

    stream_server
        .fn_handler("/stream", Method::Get, |request| {
            let mut response = request.into_response(
                200,
                Some("OK"),
                &[
                    ("Content-Type", "multipart/x-mixed-replace; boundary=frame"),
                    ("Cache-Control", "no-store"),
                ],
            )?;

            let mut window_start = std::time::Instant::now();
            let mut frames_sent = 0_u32;
            let mut bytes_sent = 0_u64;

            loop {
                let fb = unsafe { camera::esp_camera_fb_get() };
                if fb.is_null() {
                    break;
                }

                let frame = unsafe { &*fb };
                if frame.format != camera::pixformat_t_PIXFORMAT_JPEG
                    || frame.buf.is_null()
                    || frame.len == 0
                {
                    unsafe {
                        camera::esp_camera_fb_return(fb);
                    }
                    break;
                }

                let jpeg = unsafe { std::slice::from_raw_parts(frame.buf, frame.len) };
                let part_header = format!(
                    "--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                    jpeg.len(),
                );
                let jpeg_len = jpeg.len();
                let sent = response
                    .write_all(part_header.as_bytes())
                    .and_then(|()| response.write_all(jpeg))
                    .and_then(|()| response.write_all(b"\r\n"));

                unsafe { camera::esp_camera_fb_return(fb) };
                sent?;

                frames_sent += 1;
                bytes_sent += jpeg_len as u64;

                let elapsed = window_start.elapsed();
                if elapsed.as_secs() >= 5 {
                    let seconds = elapsed.as_secs_f64();
                    let fps = f64::from(frames_sent) / seconds;
                    let kib_per_second = bytes_sent as f64 / seconds / 1024.0;
                    log::info!("MJPEG: {fps:.1} fps, {kib_per_second:.1} KiB/s");

                    window_start = std::time::Instant::now();
                    frames_sent = 0;
                    bytes_sent = 0;
                }
            }

            response.write_all(b"--frame--\r\n")
        })
        .expect("could not register /stream");

    log::info!("ESP32 HTTP server ready");

    loop {
        std::thread::sleep(std::time::Duration::from_secs(2));

        let result = wifi.is_up().and_then(|up| {
            if up {
                return Ok(());
            }

            if !wifi.is_connected()? {
                log::info!("Reconnecting Wi-Fi");
                wifi.connect()?;
            }

            wifi.wait_netif_up()?;
            let ip = wifi.wifi().sta_netif().get_ip_info()?.ip;
            log::info!("Wi-Fi restored at {ip}");
            Ok(())
        });

        if let Err(err) = result {
            log::warn!("Wi-Fi recovery failed ({err})")
        }
    }
}

fn init_camera() -> Result<(), sys::EspError> {
    let mut config = camera::camera_config_t {
        pin_pwdn: -1,
        pin_reset: -1,

        pin_xclk: 38,
        pin_pclk: 41,
        pin_vsync: 17,
        pin_href: 18,

        pin_d0: 45,
        pin_d1: 47,
        pin_d2: 48,
        pin_d3: 46,
        pin_d4: 42,
        pin_d5: 40,
        pin_d6: 39,
        pin_d7: 21,

        xclk_freq_hz: 20_000_000,
        sccb_i2c_port: 0,

        pixel_format: camera::pixformat_t_PIXFORMAT_JPEG,
        frame_size: camera::framesize_t_FRAMESIZE_VGA,
        jpeg_quality: 12,
        fb_count: 2,
        fb_location: camera::camera_fb_location_t_CAMERA_FB_IN_PSRAM,
        grab_mode: camera::camera_grab_mode_t_CAMERA_GRAB_WHEN_EMPTY,

        ..Default::default()
    };

    config.__bindgen_anon_1.pin_sccb_sda = -1;
    config.__bindgen_anon_2.pin_sccb_scl = -1;

    sys::EspError::convert(unsafe { camera::esp_camera_init(&config) })
}

fn log_first_frame() {
    let fb = unsafe { camera::esp_camera_fb_get() };

    if fb.is_null() {
        log::warn!("Could not capture first frame");
        return;
    }

    let frame = unsafe { &*fb };
    let jpeg_header_ok = frame.len >= 2
        && !frame.buf.is_null()
        && unsafe { std::slice::from_raw_parts(frame.buf, 2) == [0xff, 0xd8] };

    log::info!(
        "First frame: {}x{}, {} bytes, JPEG header: {}",
        frame.width,
        frame.height,
        frame.len,
        jpeg_header_ok
    );

    unsafe { camera::esp_camera_fb_return(fb) };
}
