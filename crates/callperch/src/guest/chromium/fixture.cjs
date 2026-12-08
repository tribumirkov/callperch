"use strict";

// Offline DOM fixture for the supported English guest and toolbar layouts.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");

let nextX = 0;
const cues = new Map();
class Element {
    constructor(attributes = {}, tagName = "DIV") {
        this.tagName = tagName;
        this.attributes = {...attributes};
        this.children = [];
        this.x = nextX += 20;
        cues.set(this.x + 5, this);
    }
    append(...children) {
        this.children.push(...children);
        for (const child of children) child.parentElement = this;
    }
    get childNodes() { return this.children; }
    get id() { return this.getAttribute("id") ?? ""; }
    getAttribute(key) { return this.attributes[key] ?? null; }
    hasAttribute(key) { return key in this.attributes; }
    checkVisibility({opacityProperty} = {}) { return !this.hidden && !(opacityProperty && this.transparent); }
    matches(selector) { return selector === ":disabled" && this.disabled; }
    closest(selector) {
        if (selector === '[aria-disabled="true"]' && this.getAttribute("aria-disabled") === "true") {
            return this;
        }
        return this.parentElement?.closest(selector);
    }
    getBoundingClientRect() {
        return {width: 10, height: 10, top: 0, bottom: 10, left: this.x, right: this.x + 10};
    }
    contains(element) { return this === element; }
}
class Button extends Element {
    tagName = "BUTTON";
    type = "button";
    click() { this.onClick(); }
}
class Input extends Element {
    tagName = "INPUT";
    type = "text";
    click() { this.checked = !this.checked; }
    #value = "";
    get value() { return this.#value; }
    set value(value) { this.#value = value; }
    dispatchEvent(event) { assert.equal(event.type, "input"); }
}

const script = fs.readFileSync(require("node:path").join(__dirname, "guest.js"), "utf8");
const configuredName = "Callperch 'guest' \\ ` ${guest}";
const trace = [];
const lightTrace = [];

function guestPage(path, body) {
    const location = {href: path};
    const window = {origin: new URL(path).origin};
    window.top = window;
    const document = {body, visibilityState: "visible", elementFromPoint: x => cues.get(x)};
    const execute = vm.runInNewContext(`(${script})`, {
        window, location, document, URL, TextEncoder, Event,
        HTMLButtonElement: Button, HTMLInputElement: Input,
        innerWidth: 100000, innerHeight: 100, performance,
    });
    const observe = () => JSON.parse(JSON.stringify(execute(path)));
    const apply = (snapshot, index, action, name = null) => execute(path, index, action, name, snapshot);
    return {location, window, execute, observe, apply};
}

function provider(path, teams) {
    const origin = new URL(path).origin;
    const root = new Element({}, "MAIN");
    const shell = new Element();
    const body = new Element();
    body.append(shell);
    shell.append(root);
    const {location, window, execute, observe, apply} = guestPage(path, body);
    const label = value => ({"aria-label": value});
    const textButton = (text, attributes = {}) => {
        const button = new Button(attributes);
        const span = new Element({}, "SPAN");
        span.append({nodeType: 3, data: text});
        button.append(span);
        return button;
    };
    const capture = stage => {
        const snapshot = observe();
        trace.push({stage, snapshot});
        return snapshot;
    };
    const input = new Input({placeholder: teams ? "Enter name" : "Your name"});
    const camera = teams ? new Input({"data-tid": "toggle-video"}) : new Button(label("Turn off camera"));
    const mic = teams ? new Input({"data-tid": "toggle-mute"}) : new Button(label("Turn off microphone"));
    const join = teams ? textButton("Join now", {"data-tid": "prejoin-join-button"}) : textButton("Ask to join");
    const controls = new Element();
    controls.append(input, camera, mic, join);
    const prejoin = () => {
        root.children = [];
        root.append(controls);
    };
    if (teams) {
        for (const device of [camera, mic]) {
            device.type = "checkbox";
            device.checked = true;
        }
        const browser = textButton("Continue on this browser", {"data-tid": "joinOnWeb"});
        root.append(browser);
        browser.onClick = prejoin;
        assert.equal(apply(capture("browser"), 0, "continue"), true);
    } else {
        camera.onClick = () => { camera.attributes["aria-label"] = "Turn on camera"; };
        mic.onClick = () => { mic.attributes["aria-label"] = "Turn on microphone"; };
        prejoin();
    }
    const chat = new Element({role: "log", "aria-label": "Meeting chat"});
    const nested = new Element();
    nested.append(new Input(input.attributes), new Button(camera.attributes),
        new Button(mic.attributes), textButton(teams ? "Join now" : "Ask to join", join.attributes),
        new Element({role: "status", ...label("Sign in to join this meeting")}));
    chat.append(nested);
    controls.append(chat);
    const hidden = textButton(teams ? "Join now" : "Ask to join", join.attributes);
    hidden.hidden = true;
    controls.append(hidden);
    assert.equal(apply(capture("camera"), 1, "device"), true);
    assert.equal(apply(capture("mic"), 2, "device"), true);
    assert.equal(apply(capture("name"), 0, "name", configuredName), true);
    assert.equal(input.value, configuredName);

    let snapshot = capture("ready");
    input.value = "changed";
    assert.equal(apply(snapshot, 3, "submit"), false);
    input.value = configuredName;
    snapshot = capture("ready");
    const savedCamera = {...camera.attributes};
    if (teams) camera.checked = true;
    else camera.attributes = label("Turn off camera");
    assert.equal(apply(snapshot, 3, "submit"), false);
    if (teams) camera.checked = false;
    camera.attributes = {...savedCamera};

    snapshot = capture("ready");
    controls.children[3] = textButton(teams ? "Join now" : "Ask to join", join.attributes);
    controls.children[3].parentElement = controls;
    assert.equal(apply(snapshot, 3, "submit"), false);
    controls.children[3] = join;

    snapshot = capture("ready");
    camera.attributes["aria-hidden"] = "true";
    assert.equal(apply(snapshot, 3, "submit"), false);
    capture("hidden device");
    delete camera.attributes["aria-hidden"];
    camera.attributes["aria-checked"] = "true";
    capture("conflicting device state");
    camera.attributes = savedCamera;

    controls.append(textButton(teams ? "Join now" : "Ask to join", join.attributes));
    capture("duplicate");
    controls.children.pop();
    join.attributes.type = join.type = "submit";
    capture("unexpected button type");
    delete join.attributes.type;
    join.type = "button";
    shell.append(new Element({}, "MAIN"));
    capture("conflicting roots");
    shell.children.pop();

    snapshot = capture("ready");
    const replacement = new Element({}, "MAIN");
    shell.children.pop();
    replacement.append(controls);
    shell.append(replacement);
    assert.equal(apply(snapshot, 3, "submit"), false);
    shell.children.pop();
    controls.parentElement = root;
    capture("missing root");
    shell.append(root);
    root.append(...Array.from({length: 513}, () => new Element()));
    capture("overflow");
    root.children.length -= 513;

    snapshot = capture("ready");
    window.top = {};
    assert.equal(apply(snapshot, 3, "submit"), false);
    assert.equal(execute(path).nodes, null);
    window.top = window;
    snapshot = capture("ready");
    location.href = "https://accounts.google.com/challenge";
    window.origin = "https://accounts.google.com";
    assert.equal(apply(snapshot, 3, "submit"), location.href);
    assert.equal(capture("sign-in origin").nodes, null);
    location.href = path;
    window.origin = origin;

    const toolbar = new Element({role: "toolbar"});
    const leave = new Button(teams ? {id: "hangup-button", ...label("Leave")} : label("Leave call"));
    const video = new Button(teams ? {id: "video-button", ...label("Turn camera on")} : label("Turn on camera"));
    const audio = new Button(teams ? {id: "mic-button", ...label("Unmute mic")} : label("Turn on microphone"));
    toolbar.append(leave, video, audio);
    root.append(toolbar);
    capture("conflicting states");
    root.children.pop();

    join.onClick = () => {
        root.children = [];
        const message = teams ? "You've joined the meeting" : "You're in the meeting";
        nested.append(new Element({role: "status", ...label(message)}), toolbar);
        root.append(chat, new Element({role: "status", ...label(message)}));
    };
    assert.equal(apply(capture("ready"), 3, "submit"), true);
    capture("untrusted room cues");
    root.append(toolbar);
    leave.hidden = true;
    capture("hidden toolbar control");
    leave.hidden = false;
    capture("admitted");
    root.children.pop();
    capture("toolbar disappeared");
}

function lightTeamsPrejoin() {
    const path = "https://teams.microsoft.com/light-meetings/launch";
    const wrap = (element, count) => {
        for (let i = 0; i < count; i++) {
            const wrapper = new Element({}, i % 2 ? "SPAN" : "DIV");
            wrapper.append(element);
            element = wrapper;
        }
        return element;
    };
    const owner = () => new Element({role: "region", "data-tid": "calling-prejoin-screen"});
    const nameField = () => new Input({
        type: "text", placeholder: "Type your name", "data-tid": "prejoin-display-name-input",
    });
    const toggle = tid => {
        const input = new Input({type: "checkbox", role: "switch", "data-tid": tid});
        input.type = "checkbox";
        input.checked = true;
        return input;
    };
    const joinButton = () => new Button({
        type: "button", "data-tid": "prejoin-join-button", "aria-label": "Join now",
    });
    const root = owner();
    const body = new Element({}, "BODY");
    const shell = wrap(root, 3);
    body.append(shell);
    const {location, observe, apply} = guestPage(path, body);
    location.href += "?fixture=light-guest";

    const input = nameField();
    const camera = toggle("toggle-video");
    const mic = toggle("toggle-mute");
    const join = joinButton();
    const video = new Element({role: "toolbar", "aria-label": "Video options"});
    const audio = new Element({role: "radiogroup", "aria-label": "Audio options"});
    const videoRegion = new Element({role: "region"});
    const audioRegion = new Element({role: "region"});
    video.append(wrap(camera, 1), toggle("toggle-mute"));
    audio.append(wrap(mic, 6), toggle("toggle-video"));
    videoRegion.append(wrap(video, 2));
    audioRegion.append(wrap(audio, 2));
    root.append(wrap(input, 10), wrap(videoRegion, 2), wrap(audioRegion, 2), wrap(join, 2));

    // Copies outside the owner, inside chat, and in the wrong media group
    // cannot supply actionable cues or admission evidence.
    const chat = new Element({role: "log"});
    chat.append(owner(), nameField(), joinButton());
    const toolbar = new Element({role: "toolbar"});
    toolbar.append(
        new Button({id: "hangup-button", "aria-label": "Leave"}),
        new Button({id: "video-button", "aria-label": "Turn camera on"}),
        new Button({id: "mic-button", "aria-label": "Unmute mic"}),
        toggle("toggle-video"), toggle("toggle-mute"),
    );
    const strayVideo = new Element({role: "toolbar", "aria-label": "Video options"});
    strayVideo.append(toggle("toggle-video"));
    root.append(chat, toolbar, strayVideo, toggle("toggle-video"), toggle("toggle-mute"));
    body.append(nameField(), joinButton(), toggle("toggle-video"), toggle("toggle-mute"));
    const hiddenOwner = owner();
    hiddenOwner.hidden = true;
    body.append(hiddenOwner);

    const snapshot = observe();
    assert.equal(snapshot.url, location.href);
    assert.deepEqual(snapshot.nodes, [
        {role: "textbox", label: "Enter name", value: "", checked: null, enabled: true},
        {role: "switch", label: "Camera", value: null, checked: true, enabled: true},
        {role: "switch", label: "Microphone", value: null, checked: true, enabled: true},
        {role: "button", label: "Join now", value: null, checked: null, enabled: true},
    ]);
    assert.equal(apply(snapshot, 3, "submit"), false);
    assert.equal(apply(observe(), 1, "device"), true);
    assert.equal(camera.checked, false);
    assert.equal(apply(observe(), 3, "submit"), false);
    assert.equal(apply(observe(), 2, "device"), true);
    assert.equal(mic.checked, false);
    assert.equal(apply(observe(), 0, "name", configuredName), true);

    let ready = observe();
    input.value = "changed";
    assert.equal(apply(ready, 3, "submit"), false);
    input.value = configuredName;
    ready = observe();
    mic.checked = true;
    assert.equal(apply(ready, 3, "submit"), false);
    mic.checked = false;

    ready = observe();
    cues.set(camera.x + 5, toolbar);
    assert.equal(apply(ready, 3, "submit"), false);
    assert.equal(observe().nodes[1].enabled, false);
    cues.set(camera.x + 5, camera);

    ready = observe();
    video.attributes["aria-label"] = "Meeting controls";
    assert.equal(apply(ready, 3, "submit"), false);
    const missingCamera = observe();
    assert.deepEqual(missingCamera.nodes.map(node => node.label), ["Enter name", "Microphone", "Join now"]);
    assert.equal(apply(missingCamera, 2, "submit"), false);
    video.attributes["aria-label"] = "Video options";

    const joinParent = join.parentElement;
    ready = observe();
    joinParent.children.pop();
    joinParent.append(joinButton());
    assert.equal(apply(ready, 3, "submit"), false);
    joinParent.children.pop();
    joinParent.append(join);

    for (const [parent, duplicate] of [
        [root, nameField()], [video, toggle("toggle-video")], [audio, toggle("toggle-mute")],
        [root, joinButton()], [audioRegion, new Element(audio.attributes)], [root, owner()],
        [body, owner()],
    ]) {
        parent.append(duplicate);
        assert.equal(observe().nodes, null);
        parent.children.pop();
    }

    mic.attributes["aria-checked"] = "true";
    assert.equal(observe().nodes, null);
    delete mic.attributes["aria-checked"];
    const cameraParent = camera.parentElement;
    cameraParent.children.pop();
    const fakeCamera = nameField();
    fakeCamera.attributes["data-tid"] = "toggle-video";
    cameraParent.append(fakeCamera);
    assert.equal(observe().nodes, null);
    cameraParent.children.pop();
    cameraParent.append(camera);
    join.type = "submit";
    assert.equal(observe().nodes, null);
    join.type = "button";
    root.append(wrap(nameField(), 14));
    assert.equal(observe().nodes, null);
    root.children.pop();

    let submitted = false;
    join.onClick = () => {
        assert.equal(input.value, configuredName);
        assert.equal(camera.checked, false);
        assert.equal(mic.checked, false);
        body.children.shift();
        submitted = true;
    };
    assert.equal(apply(observe(), 3, "submit"), true);
    assert.equal(submitted, true);
    assert.deepEqual(observe().nodes, []);

    body.append(shell);
    const dialog = new Element({
        role: "alertdialog", "aria-modal": "true", "data-tid": "get-user-media-wrapper",
    });
    const decline = new Button();
    decline.append({nodeType: 3, data: "Continue without audio or video"});
    dialog.append(decline);
    body.append(dialog);
    decline.onClick = () => {
        body.children.pop();
        for (const device of [camera, mic]) {
            device.disabled = true;
            device.transparent = true;
        }
    };
    const permission = observe();
    assert.deepEqual(permission.nodes.map(node => node.label), ["Continue without audio or video"]);
    assert.equal(apply(permission, 3, "submit"), false);
    lightTrace.push({stage: "permission", snapshot: permission});
    assert.equal(apply(observe(), 0, "decline_devices"), true);

    const locked = observe();
    assert.deepEqual(locked.nodes.slice(1, 3).map(node => [node.enabled, node.checked]),
        [[false, false], [false, false]]);
    lightTrace.push({stage: "locked off", snapshot: locked});
    camera.checked = true;
    assert.equal(apply(observe(), 3, "submit"), false);
    lightTrace.push({stage: "locked on", snapshot: observe()});
    camera.checked = false;
    join.onClick = () => { submitted = true; };
    submitted = false;
    assert.equal(apply(observe(), 3, "submit"), true);
    assert.equal(submitted, true);

    const lobby = new Element({role: "region", "data-tid": "calling-lobby-screen"});
    chat.append(lobby);
    assert.deepEqual(observe().nodes.map(node => node.label), ["Enter name", "Camera", "Microphone", "Join now"]);
    chat.children.pop();
    body.children.splice(body.children.indexOf(shell), 1, wrap(lobby, 8));
    const pendingAdmission = observe();
    assert.equal(pendingAdmission.nodes.length, 1);
    assert.equal(pendingAdmission.nodes[0].enabled, false);
    assert.equal(apply(pendingAdmission, 0, "submit"), false);
    lightTrace.push({stage: "lobby", snapshot: pendingAdmission});

    const roomToolbar = new Element({role: "toolbar"});
    const hangup = new Button({id: "hangup-button"});
    const inRoomCamera = new Button({id: "video-button"});
    const inRoomMic = new Button({id: "mic-button"});
    inRoomMic.disabled = true;
    const roomMain = new Element({role: "main"});
    roomMain.append(new Button({id: "mic-button"}));
    roomToolbar.append(hangup, wrap(inRoomCamera, 1), wrap(inRoomMic, 1));
    body.children = [];
    body.append(wrap(roomToolbar, 6), wrap(roomMain, 6), new Element({role: "toolbar"}));
    const room = observe();
    assert.equal(room.nodes[0].label, "You've joined the meeting");
    assert.equal(apply(room, 0, "submit"), false);
    lightTrace.push({stage: "room", snapshot: room});

    roomToolbar.children.pop();
    assert.deepEqual(observe().nodes, []);
    roomToolbar.append(wrap(inRoomMic, 1), new Button({id: "hangup-button"}));
    assert.equal(observe().nodes, null);
}

provider("https://meet.google.com/abc-defg-hij", false);
provider("https://teams.microsoft.com/meet/123", true);
lightTeamsPrejoin();
console.log(JSON.stringify({configuredName, trace, lightTrace}));
