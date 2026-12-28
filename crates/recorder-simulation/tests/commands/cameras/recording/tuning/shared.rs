//! Two independent Live pages with the real recorder-side control service.

use super::*;

fn view(tab: &mut Chromium, camera: &str, mode: &str) {
    tab.wait_for(&format!(
        "document.querySelector('.card[data-selected]')?.ariaLabel === '{camera}'
         && document.querySelector('.card[data-selected] .view').hasAttribute('data-native') === {}
         && document.querySelector('#{mode}').ariaPressed === 'true'
         && !document.querySelector('.card[data-selected] canvas').hidden
         && document.querySelector('#adjusted-camera').textContent === '{camera}'",
        mode == "native"
    ));
}

/// Hold the page's actual edit until the new controller has made another
/// change. Only remove the client timeout so the server decides its fate.
fn delay_display_edit(tab: &mut Chromium) {
    tab.run(
        "const send = window.fetch.bind(window);
         window.fetch = (url, options) => {
           if (new URL(url.url ?? url, location.href).pathname !== '/api/display') return send(url, options);
           window.fetch = send;
           return new Promise(resolve => {
             window.sendLate = async () => {
               const response = await send(url, {...options, signal: null});
               resolve(response);
               return response.status;
             };
           });
         }; 0",
    );
}

#[test]
#[ignore = "needs a Chromium"]
fn live_pages_share_the_view_and_transfer_control_on_takeover() {
    let rig = live::configured("port = 0");
    let mut first = Chromium::start();
    let mut second = Chromium::start();
    let (_screen, _terminal, mut recorder, _) = rig.guarded_keyboard(None);
    let port = live::port(&rig);
    let state = || page::get(port, "/api/state").json();
    for tab in [&mut first, &mut second] {
        tab.open(&format!("http://127.0.0.1:{port}/?panel=settings"));
        tab.wait_for(
            "document.querySelector('#phase').textContent === 'Locked'
             && !document.querySelector('#claim').hidden && !document.querySelector('#native').disabled",
        );
        view(tab, "camera1", "fit");
    }

    // Before anyone claims control either page can change the shared view.
    // A held slider belongs to the camera selected at pointerdown.
    second.run(
        "const slider = document.querySelector('[name=clipLimit]');
         slider.dispatchEvent(new PointerEvent('pointerdown', {pointerId: 7, bubbles: true}))",
    );
    first.click(".card:nth-child(2) .view");
    view(&mut second, "camera2", "fit");
    assert_eq!(
        second.run(
            "const previous = slider.value;
             slider.value = '42';
             slider.dispatchEvent(new Event('input', {bubbles: true}));
             slider.dispatchEvent(new PointerEvent('pointerup', {pointerId: 7, bubbles: true}));
             slider.value === previous",
        ),
        true
    );
    click(&mut second, "#native");
    view(&mut first, "camera2", "native");
    let native = state();
    assert_eq!(native["viewport"]["camera"], "camera2");
    assert_eq!(native["viewport"]["mode"], "native");
    assert_eq!(
        native["viewport"]["region"],
        json!({"x": 0, "y": 0, "width": 80, "height": 60})
    );

    click(&mut first, "#claim");
    first.wait_for(
        "!document.querySelector('#release').hidden && !document.querySelector('#fit').disabled",
    );
    second.wait_for(
        "!document.querySelector('#take-over').hidden && document.querySelector('#fit').disabled
         && document.querySelector('[name=edges]').disabled",
    );
    assert_eq!(
        second.run("document.querySelector('#settings-camera').disabled"),
        true
    );
    // A native selection event may arrive after the page loses control.
    assert_eq!(
        second.run(
            "const chooser = document.querySelector('#settings-camera');
             chooser.value = 'camera1';
             chooser.dispatchEvent(new Event('change'));
             chooser.value",
        ),
        "camera2"
    );
    second.run("document.querySelector('.card:first-child .view').focus()");
    second.press("Enter");
    view(&mut second, "camera2", "native");
    click(&mut first, "#fit");
    view(&mut second, "camera2", "fit");

    click(&mut first, "#display");
    click(&mut first, "[name=edges]");
    second.wait_for("document.querySelector('[name=edges]').checked");
    first.wait_for("document.querySelector('#display-progress').textContent === ''");
    delay_display_edit(&mut first);
    click(&mut first, "[name=edges]");
    first.wait_for("typeof window.sendLate === 'function'");

    click(&mut second, "#take-over");
    second.wait_for(
        "!document.querySelector('#release').hidden && !document.querySelector('#native').disabled
         && !document.querySelector('[name=edges]').disabled",
    );
    first.wait_for(
        "document.querySelector('#native').disabled && document.querySelector('[name=edges]').disabled
         && document.querySelector('[name=edges]').checked",
    );
    assert_eq!(second.run("chooser.disabled"), false);
    assert_eq!(
        first.run("document.querySelector('#settings-camera').disabled"),
        true
    );
    click(&mut second, "#display");
    click(&mut second, "[name=clipping]");
    first.wait_for("document.querySelector('[name=clipping]').checked");
    assert_eq!(first.run("sendLate()"), 422);
    let after = state();
    assert_eq!(after["display"]["camera2"]["edges"], true);
    assert_eq!(after["display"]["camera2"]["clipping"], true);
    assert_eq!(after["viewport"]["camera"], "camera2");
    assert_eq!(after["viewport"]["mode"], "fit");
    assert!(after["viewport"]["region"].is_null());

    second.click(".card:first-child .view");
    view(&mut first, "camera1", "fit");
    first.wait_for("document.querySelector('#settings-camera').value === 'camera1'");
    click(&mut second, "#native");
    view(&mut first, "camera1", "native");
    assert_eq!(
        first.run("document.querySelector('#display-problem').textContent"),
        ""
    );
    signal(recorder.child(), Signal::INT);
    let last = rig.finish(recorder.into_child(), 0);
    assert_eq!(last["summary"]["accepted"], 0);
    assert_eq!(rig.board().calls(Step::StartTriggers), 1);
}
