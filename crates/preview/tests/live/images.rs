//! What is in the pictures.

use crate::recorder::{Page, Recorder, get, post};
use cam_recorder_model::{CameraName, PixelFormat};
use serde_json::json;

/// Differs between groups, cameras and neighbouring pixels in all bits.
fn sample(group: u64, camera: CameraName, x: usize, y: usize) -> u16 {
    let mixed = group * 1_000_003 + camera as u64 * 7919 + y as u64 * 4099 + x as u64;
    (mixed.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 48) as u16
}

struct Picture {
    width: usize,
    samples: Vec<u8>,
}

fn decode(file: &[u8], channels: usize) -> Picture {
    let mut reader = png::Decoder::new(std::io::Cursor::new(file))
        .read_info()
        .unwrap();
    let mut samples = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut samples).unwrap();
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
    assert_eq!(info.color_type.samples(), channels);
    Picture {
        width: info.width as usize,
        samples,
    }
}

/// The group whose samples these are.
fn group_of(picture: &Picture, expected: impl Fn(u64, usize, usize) -> u8) -> Option<u64> {
    (0..10).find(|&group| {
        picture.samples.iter().enumerate().all(|(index, &sample)| {
            sample == expected(group, index % picture.width, index / picture.width)
        })
    })
}

#[test]
fn every_pixel_is_the_upper_part_of_its_sample() {
    // camera1 is reduced by 3 because of its width, camera4 by 2 because of its
    // height.
    let cameras = [(1, 304, 50, 90), (4, 48, 98, 0)];
    let limits = "port = 0\nmax_width = 102\nmax_height = 50";
    for format in PixelFormat::ALL {
        let recorder = Recorder::start(&cameras, format, limits, sample);
        let shift = format.significant_bits() - 8;
        let eight = move |group, camera, x, y| {
            ((sample(group, camera, x, y) & format.max_sample()) >> shift) as u8
        };
        let mut page = Page::new(recorder.port, "a");
        let (header, files) = page.images();
        let cameras = header["cameras"].as_array().unwrap();
        assert_eq!(cameras[0]["name"], "camera1");
        assert_eq!(cameras[0]["step"], 3);
        assert_eq!(cameras[1]["name"], "camera4");
        assert_eq!(cameras[1]["step"], 2);
        let whole = json!({"x": 0, "y": 0, "width": 304, "height": 50});
        assert_eq!(cameras[0]["region"], whole);

        let pictures = [decode(&files[0], 1), decode(&files[1], 1)];
        assert_eq!(pictures.each_ref().map(|picture| picture.width), [102, 24]);
        assert_eq!(pictures[0].samples.len(), 102 * 17);
        let first = group_of(&pictures[0], |group, x, y| {
            eight(group, CameraName::Camera1, 3 * x, 3 * y)
        });
        let second = group_of(&pictures[1], |group, x, y| {
            eight(group, CameraName::Camera4, 2 * x, 2 * y)
        });
        assert!(first.is_some(), "{format}");
        assert_eq!(first, second, "both images are of the same group");

        // Parts of the large image, pixel by pixel, up to its last corner.
        for (x, y, width, height) in [
            (0, 0, 40, 30),
            (264, 20, 40, 30),
            (303, 49, 1, 1),
            (0, 0, 304, 50),
        ] {
            page.wish = format!("&crop=camera1:{x},{y},{width},{height}");
            let (header, files) = page.images();
            let camera = &header["cameras"][0];
            assert_eq!(camera["step"], 1);
            let region = json!({"x": x, "y": y, "width": width, "height": height});
            assert_eq!(camera["region"], region);
            let picture = decode(&files[0], 1);
            assert_eq!(
                (picture.width, picture.samples.len()),
                (width, width * height)
            );
            let group = group_of(&picture, |group, column, row| {
                eight(group, CameraName::Camera1, x + column, y + row)
            });
            assert!(group.is_some(), "{format} {region}");
            assert_eq!(header["cameras"][1]["step"], 2);
        }
    }
}

#[test]
fn an_independent_crop_uses_native_samples_and_never_changes_the_shared_view() {
    let cameras = [(1, 64, 64, 0), (2, 64, 64, 0)];
    let recorder = Recorder::start_with(
        &cameras,
        PixelFormat::Mono8,
        "port = 0\nmax_width = 32",
        sample,
        cam_recorder_preview::Services::default()
            .presentation(|_, _, lease, _| lease == Some("owner")),
    );
    let port = recorder.port;
    let mut viewer = Page::new(port, "viewer");
    viewer.wish = "&independent=1&crop=camera2:5,3,9,7".into();
    let mut follower = Page::new(port, "follower");
    let session = recorder.state()["session"].as_str().unwrap().to_owned();
    let edit = format!(
        "/api/viewport?session={session}&generation=1&client=operator&run=run&revision=1&camera=camera1&mode=native&scale=1&region=0,0,8,8"
    );
    assert_eq!(post(port, &format!("{edit}&independent=1")).status, 422);
    let response = post(port, &format!("{edit}&lease=owner"));
    assert_eq!(response.status, 200);
    let shared = response.json()["viewport"].clone();

    let (header, files) = viewer.images();
    assert!(header["viewport"].is_null());
    assert!(viewer.state.get("viewport").is_none());
    assert_eq!(header["cameras"][0]["step"], 2);
    assert_eq!(header["cameras"][1]["step"], 1);
    let image = decode(&files[1], 1);
    assert_eq!((image.width, image.samples.len()), (9, 9 * 7));
    assert!(
        group_of(&image, |group, x, y| {
            sample(group, CameraName::Camera2, x + 5, y + 3) as u8
        })
        .is_some()
    );

    let (header, _) = follower.images();
    assert_eq!(header["viewport"], shared);
    assert_eq!(header["cameras"][0]["region"], shared["region"]);
    assert_eq!(header["cameras"][1]["step"], 2);
    viewer.wish = "&independent=1".into();
    let (fit, _) = viewer.images();
    assert_eq!(fit["cameras"][0]["step"], 2);
    assert_eq!(fit["cameras"][1]["step"], 2);
    viewer.wish = "&independent=1&crop=camera2:5,3,90,7".into();
    assert_eq!(crate::recorder::read(viewer.send()).status, 422);
    assert_eq!(recorder.state()["viewport"], shared);
}

#[test]
fn display_settings_hold_for_all_pages_and_one_camera() {
    let cameras = [(1, 64, 64, 0), (2, 64, 64, 0)];
    // Clipped in the upper half.
    let recorder = Recorder::start(&cameras, PixelFormat::Mono12, "port = 0", |_, _, _, y| {
        if y < 32 { 4090 } else { 1600 }
    });
    let port = recorder.port;
    let mut pages = [Page::new(port, "a"), Page::new(port, "b")];
    for page in &mut pages {
        page.wish = "&histogram=camera2".into();
        let (header, files) = page.images();
        assert_eq!(decode(&files[1], 1).samples[0], 255);
        assert!(header["cameras"][0].get("histogram").is_none());
        assert!(header["cameras"][0].get("auto_clahe").is_none());
        // One of the 31 rows of probes crosses the change in brightness.
        assert_eq!(
            header["cameras"][1]["auto_clahe"],
            json!({"clipLimit": 11, "tileGridSize": 8})
        );
        let histogram = &header["cameras"][1]["histogram"];
        assert_eq!(
            (&histogram[255], &histogram[100]),
            (&json!(2048), &json!(2048))
        );
    }

    let settings = "{%22clipping%22:true,%22hdrLevel%22:2}";
    let session = pages[0].state_session();
    let target = format!("/api/display?session={session}&camera=camera2&settings={settings}");
    let answer = post(port, &target);
    assert_eq!(answer.status, 200);
    let version = answer.json()["version"].as_u64().unwrap();
    for page in &mut pages {
        while page.state["version"].as_u64() < Some(version) {
            page.ask();
        }
        let expected = json!({"camera2": {"clipping": true, "hdrLevel": 2}});
        assert_eq!(page.state["display"], expected);
        // The one after an image that was in work already.
        page.images();
        let (header, files) = page.images();
        assert!(header["display_version"].as_u64() >= Some(version));
        assert_eq!(decode(&files[0], 1).samples[0], 255);
        let colours = decode(&files[1], 3).samples;
        assert_eq!(colours[..3], [255, 40, 40]);
        assert_eq!(colours[3 * 64 * 40..][..3], [100, 100, 100]);
        // The histogram is that of the image without the settings.
        assert_eq!(header["cameras"][1]["histogram"][255], 2048);
        assert_eq!(header["cameras"][1]["auto_clahe"]["clipLimit"], 11);
    }
}

#[test]
fn low_bandwidth_sends_only_reduced_grayscale_as_jpeg_to_all_pages() {
    // Noise, so identical adjacent rows cannot make a smaller PNG than JPEG.
    fn noise(_: u64, camera: CameraName, x: usize, y: usize) -> u16 {
        let a = u32::from(sample(0, camera, x, y));
        let b = u32::from(sample(1, camera, y, x));
        ((a * b) >> 12) as u16
    }
    let cameras = [(1, 320, 128, 0), (2, 64, 64, 0)];
    let recorder = Recorder::start(
        &cameras,
        PixelFormat::Mono8,
        "port = 0\nmax_width = 160",
        noise,
    );
    let port = recorder.port;
    let mut pages = [Page::new(port, "a"), Page::new(port, "b")];
    let (header, original) = pages[0].images();
    assert_eq!(pages[0].state["low_bandwidth"], false);
    let session = header["session"].as_str().unwrap();
    let change = |revision, enabled| {
        post(
            port,
            &format!(
                "/api/bandwidth?session={session}&generation=1&revision={revision}&enabled={enabled}"
            ),
        )
    };
    let accepted = change(1_u64, true);
    assert_eq!(accepted.status, 200);
    let revision = accepted.json()["encoding_version"].as_u64().unwrap();
    assert_eq!(change(1, false).status, 422);
    assert_eq!(get(port, "/api/bandwidth").status, 405);
    for page in &mut pages {
        let (header, files) = page.images();
        assert_eq!(page.state["low_bandwidth"], true);
        assert!(header["display_version"].as_u64().unwrap() >= revision);
        assert!(files[0].starts_with(&[0xff, 0xd8]));
        assert!(files[0].ends_with(&[0xff, 0xd9]));
        assert!(files[0].len() < original[0].len());
        assert_eq!(files[1], original[1]); // Already at native resolution.
    }
    let page = &mut pages[0];
    page.wish = "&crop=camera1:7,5,21,19".into();
    let crop = decode(&page.images().1[0], 1);
    for (i, &pixel) in crop.samples.iter().enumerate() {
        assert_eq!(
            pixel,
            noise(0, CameraName::Camera1, 7 + i % 21, 5 + i / 21) as u8
        );
    }
    page.wish.clear();
    let display = |settings: &str| {
        let target = format!("/api/display?session={session}&camera=camera1&settings={settings}");
        assert_eq!(post(port, &target).status, 200);
    };
    for overlay in ["clipping", "edges"] {
        display(&format!("{{%22{overlay}%22:true}}"));
        // Overlays use the lossless RGB format even on reduced views.
        assert_eq!(decode(&page.images().1[0], 3).width, 160);
    }
    display("{}");
    assert!(page.images().1[0].starts_with(&[0xff, 0xd8]));
    let current = recorder.state()["encoding_version"].as_u64().unwrap();
    assert_eq!(change(current, false).status, 200);
    assert_eq!(page.images().1, original);
}

#[test]
fn comparing_peaking_is_lossless_and_local_to_the_request() {
    let recorder = Recorder::start(
        &[(1, 320, 128, 0), (2, 64, 64, 0)],
        PixelFormat::Mono8,
        "port = 0\nmax_width = 160",
        |_, _, x, _| if x == 0 { 255 } else { (x % 128) as u16 },
    );
    let port = recorder.port;
    let mut viewer = Page::new(port, "viewer");
    let mut other = Page::new(port, "other");
    let (header, original) = viewer.images();
    let session = header["session"].as_str().unwrap();
    let bandwidth =
        format!("/api/bandwidth?session={session}&generation=1&revision=1&enabled=true");
    assert_eq!(post(port, &bandwidth).status, 200);
    let display = |settings| {
        let target = format!("/api/display?session={session}&camera=camera1&settings={settings}");
        assert_eq!(post(port, &target).status, 200);
    };
    display("{%22edges%22:true}");
    viewer.wish = "&compare=camera1".into();
    let (header, files) = viewer.images();
    assert_eq!(header["cameras"][0]["compared"], true);
    assert_eq!(files, original, "even a reduced comparison stays PNG");
    let (header, regular) = other.images();
    assert_eq!(header["cameras"][0].get("compared"), None);
    assert_eq!(decode(&regular[0], 3).width, 160);
    assert_eq!(other.state["display"]["camera1"]["edges"], true);

    display("{%22edges%22:true,%22clipping%22:true}");
    viewer.wish = "&compare=camera1&crop=camera1:0,5,21,19&histogram=camera1".into();
    let (header, files) = viewer.images();
    assert_eq!(header["cameras"][0]["compared"], true);
    assert_eq!(header["cameras"][0]["step"], 1);
    assert_eq!(header["cameras"][0]["histogram"][255], 64);
    let crop = decode(&files[0], 3);
    assert_eq!(crop.width, 21);
    assert_eq!(crop.samples[..6], [255, 40, 40, 1, 1, 1]);
    viewer.wish.clear();
    let (header, _) = viewer.images();
    assert_eq!(header["cameras"][0].get("compared"), None);
    assert_eq!(recorder.state()["display"]["camera1"]["edges"], true);
}

#[test]
fn live_focus_follows_the_native_region_independently_of_display_and_crop() {
    let cameras = [(1, 64, 32, 90), (2, 64, 32, 0)];
    let recorder = Recorder::start(
        &cameras,
        PixelFormat::Mono12,
        "port = 0\nmax_width = 16",
        |_, _, x, _| if x == 31 { 3007 } else { 1024 },
    );
    let mut tab = Page::new(recorder.port, "operator");
    let (header, _) = tab.images();
    assert!(header["cameras"][0].get("focus").is_none());
    assert_eq!(tab.state["focus"]["revision"], "0");
    let session = tab.state_session();
    let control = |fields: &str| {
        post(
            recorder.port,
            &format!("/api/focus?session={session}&generation=1&{fields}"),
        )
    };
    let enable = "revision=0&camera=camera1&enabled=true&region=16,8,16,16";
    for bad in [
        "revision=0&camera=camera1&enabled=true&region=16,8,7,16",
        "revision=0&camera=camera1&enabled=true&region=49,0,16,8",
        "revision=0&camera=camera1&enabled=true&region=0,0,16,8,1",
        "revision=0&camera=camera1&enabled=true&region=18446744073709551615,0,16,8",
        "revision=0&camera=camera3&enabled=true&region=0,0,16,8",
        "revision=0&camera=camera1&enabled=true",
        "revision=0&camera=camera1&enabled=false",
    ] {
        assert_eq!(control(bad).status, 422, "{bad}");
    }
    assert_eq!(
        post(
            recorder.port,
            &format!("/api/focus?session=old&generation=1&{enable}")
        )
        .status,
        422
    );
    assert_eq!(
        post(
            recorder.port,
            &format!("/api/focus?session={session}&{enable}")
        )
        .status,
        422
    );
    let accepted = control(enable);
    assert_eq!(accepted.status, 200);
    let response = accepted.json();
    let focus = &response["focus"];
    assert_eq!(
        focus,
        &json!({"revision":"1","camera":"camera1","region":{"x":16,"y":8,"width":16,"height":16}})
    );
    assert_eq!(control(enable).status, 422);
    assert_eq!(recorder.state()["focus"], *focus);

    // JPEG cannot show the single bright column at x = 31. The histogram
    // uses the reduced source, but focus uses all 12 bits at native resolution.
    let bandwidth =
        format!("/api/bandwidth?session={session}&generation=1&revision=1&enabled=true");
    assert_eq!(post(recorder.port, &bandwidth).status, 200);
    tab.wish = "&histogram=camera1".into();
    let end = std::time::Instant::now() + crate::recorder::PATIENCE;
    // Every row has one strong gradient in fifteen horizontal intervals.
    let expected = (3007.0 - 1024.0) / 4095.0 / 15.0_f64.sqrt();
    loop {
        assert!(
            std::time::Instant::now() < end,
            "no focus reading with JPEG"
        );
        let (header, files) = tab.images();
        assert!(files[0].starts_with(&[0xff, 0xd8]));
        let camera = &header["cameras"][0];
        assert_eq!(camera["histogram"][64], 16 * 8);
        assert!(camera.get("auto_clahe").is_none());
        if let Some(reading) = camera.get("focus") {
            assert!((reading["score"].as_f64().unwrap() - expected).abs() < 1e-12);
            break;
        }
    }

    let display = format!(
        "/api/display?session={session}&generation=1&camera=camera1&settings={{%22edges%22:true}}"
    );
    assert_eq!(post(recorder.port, &display).status, 200);
    // Neither the reduced whole image nor this native crop contains the edge.
    tab.wish = "&crop=camera1:0,0,8,8&histogram=camera1".into();
    let end = std::time::Instant::now() + crate::recorder::PATIENCE;
    loop {
        assert!(std::time::Instant::now() < end, "no focus reading");
        let (header, _) = tab.images();
        assert!(header["cameras"][1].get("focus").is_none());
        let camera = &header["cameras"][0];
        let Some(reading) = camera.get("focus") else {
            continue;
        };
        assert_eq!(camera["region"]["width"], 8);
        // Contrast sees a uniform 16 × 8 thumbnail, but the unreduced
        // focus region sees the single bright column at x = 31.
        assert_eq!(camera["histogram"][64], 16 * 8);
        assert!(camera.get("auto_clahe").is_none());
        assert!(camera["age_ms"].as_f64().unwrap() >= 0.0);
        assert_eq!(reading["quality"], "reliable");
        assert_eq!(reading["revision"], "1");
        assert!((reading["score"].as_f64().unwrap() - expected).abs() < 1e-12);
        if reading["peak"].is_number() {
            assert_eq!(reading["score"], reading["peak"]);
            break;
        }
    }
    assert_eq!(
        control("revision=1&camera=camera2&enabled=false").status,
        422
    );
    assert_eq!(
        control("revision=1&camera=camera1&enabled=false").status,
        200
    );
    let (header, _) = tab.images();
    assert!(header["cameras"][0].get("focus").is_none());
    assert_eq!(tab.state["focus"]["revision"], "2");
    assert!(tab.state["focus"]["camera"].is_null());
}

#[test]
fn impossible_wishes_are_refused_and_change_nothing() {
    let cameras = [(1, 4000, 2200, 0), (2, 64, 64, 0)];
    let recorder = Recorder::start(&cameras, PixelFormat::Mono8, "port = 0", |_, _, _, _| 9);
    let port = recorder.port;
    for wish in [
        "",
        "client=",
        "client=a&seen=-1",
        "client=a&version=x",
        "client=a&crop=camera2",
        "client=a&crop=camera2:0,0,65,1",
        "client=a&crop=camera2:0,0,0,1",
        "client=a&crop=camera2:0,0,1",
        "client=a&crop=camera3:0,0,1,1",
        // More than a screen can show.
        "client=a&crop=camera1:0,0,4000,2200",
        "client=a&histogram=camera9",
    ] {
        assert_eq!(
            get(port, &format!("/api/live?{wish}")).status,
            422,
            "{wish}"
        );
    }
    let session = recorder.state()["session"].as_str().unwrap().to_owned();
    for wish in [
        "camera=camera1&settings={}".to_owned(),
        "session=old&camera=camera1&settings={}".to_owned(),
        format!("session={session}&settings={{}}"),
        format!("session={session}&camera=camera3&settings={{}}"),
        format!("session={session}&camera=camera1"),
        format!("session={session}&camera=camera1&settings={{%22hdrLevel%22:9}}"),
    ] {
        assert_eq!(
            post(port, &format!("/api/display?{wish}")).status,
            422,
            "{wish}"
        );
    }
    assert_eq!(recorder.state()["display"], json!({}));
    assert_eq!(get(port, "/api/display").status, 405);
    assert_eq!(post(port, "/api/live?client=a").status, 405);
    assert_eq!(get(port, "/live/../Cargo.toml").status, 404);
}

impl Page {
    fn state_session(&mut self) -> String {
        self.ask().0["session"].as_str().unwrap().into()
    }
}
