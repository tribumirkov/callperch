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
    checkVisibility() { return !this.hidden; }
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

function provider(path, teams) {
    const origin = new URL(path).origin;
    const root = new Element({}, "MAIN");
    const shell = new Element();
    const body = new Element();
    body.append(shell);
    shell.append(root);
    const location = {href: path};
    const window = {origin};
    window.top = window;
    const document = {body, visibilityState: "visible", elementFromPoint: x => cues.get(x)};
    const execute = vm.runInNewContext(`(${script})`, {
        window, location, document, URL, TextEncoder, Event,
        HTMLButtonElement: Button, HTMLInputElement: Input,
        innerWidth: 100000, innerHeight: 100, performance,
    });
    const label = value => ({"aria-label": value});
    const textButton = (text, attributes = {}) => {
        const button = new Button(attributes);
        const span = new Element({}, "SPAN");
        span.append({nodeType: 3, data: text});
        button.append(span);
        return button;
    };
    const capture = stage => {
        const snapshot = JSON.parse(JSON.stringify(execute(path)));
        trace.push({stage, snapshot});
        return snapshot;
    };
    const apply = (snapshot, index, action, name = null) => execute(path, index, action, name, snapshot);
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

provider("https://meet.google.com/abc-defg-hij", false);
provider("https://teams.microsoft.com/meet/123", true);
console.log(JSON.stringify({configuredName, trace}));
