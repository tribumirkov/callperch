"use strict";

// Offline DOM contract. These direct-child markers and English cues are
// synthetic, pending the consented provider checks described in guest.js.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");

let nextX = 0;
const cues = new Map();
class Element {
    constructor(attributes = {}) {
        this.attributes = {...attributes};
        this.children = [];
        this.x = nextX += 20;
        cues.set(this.x + 5, this);
    }
    append(...children) {
        this.children.push(...children);
        for (const child of children) child.parentElement = this;
    }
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
    type = "button";
    click() { this.onClick(); }
}
class Input extends Element {
    type = "text";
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
    const root = new Element({"data-callperch-guest": new URL(path).hostname});
    const body = new Element();
    body.append(root);
    const location = {href: path};
    const window = {origin};
    window.top = window;
    const document = {body, visibilityState: "visible", elementFromPoint: x => cues.get(x)};
    const execute = vm.runInNewContext(`(${script})`, {
        window, location, document, URL, TextEncoder, Event,
        HTMLButtonElement: Button, HTMLInputElement: Input,
        innerWidth: 100000, innerHeight: 100, performance,
    });
    const marked = label => ({"data-callperch-cue": "", "aria-label": label});
    const status = label => new Element({...marked(label), role: "status"});
    const capture = stage => {
        const snapshot = JSON.parse(JSON.stringify(execute(path)));
        trace.push({stage, snapshot});
        return snapshot;
    };
    const apply = (snapshot, index, action, name = null) => execute(path, index, action, name, snapshot);
    const input = new Input(marked(teams ? "Enter name" : "Your name"));
    const camera = new Button(marked(teams ? "Camera" : "Turn off camera"));
    const mic = new Button(marked(teams ? "Microphone" : "Turn off microphone"));
    const join = new Button(marked(teams ? "Join now" : "Ask to join"));
    const prejoin = () => {
        root.children = [];
        root.append(input, camera, mic, join);
    };
    if (teams) {
        for (const device of [camera, mic]) {
            Object.assign(device.attributes, {role: "switch", "aria-checked": "true"});
            device.onClick = () => { device.attributes["aria-checked"] = "false"; };
        }
        const browser = new Button(marked("Continue on this browser"));
        root.append(browser);
        browser.onClick = prejoin;
        assert.equal(apply(capture("browser"), 0, "continue"), true);
    } else {
        camera.onClick = () => { camera.attributes["aria-label"] = "Turn on camera"; };
        mic.onClick = () => { mic.attributes["aria-label"] = "Turn on microphone"; };
        prejoin();
    }
    // A fake challenge in meeting content and a hidden join button are ignored.
    const chat = new Element();
    chat.append(status("Sign in to join this meeting"));
    const hidden = new Button(marked(join.getAttribute("aria-label")));
    hidden.hidden = true;
    root.append(chat, hidden);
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
    camera.attributes = teams ? {...savedCamera, "aria-checked": "true"} : marked("Turn off camera");
    assert.equal(apply(snapshot, 3, "submit"), false);
    camera.attributes = savedCamera;
    snapshot = capture("ready");
    root.children[3] = new Button(join.attributes);
    assert.equal(apply(snapshot, 3, "submit"), false);
    root.children[3] = join;

    const duplicate = new Button(join.attributes);
    root.append(duplicate);
    capture("duplicate");
    root.children.pop();
    camera.type = "submit";
    capture("unexpected button type");
    camera.type = "button";
    const otherSurface = new Element(root.attributes);
    body.append(otherSurface);
    capture("conflicting roots");
    body.children.pop();
    root.append(...Array.from({length: 65}, () => status("Unrecognized")));
    capture("overflow");
    root.children.length -= 65;
    root.append(status("Sign in to join this meeting"));
    capture("identity prompt");
    root.children.pop();
    snapshot = capture("ready");
    location.href = "https://accounts.google.com/challenge";
    window.origin = "https://accounts.google.com";
    assert.equal(apply(snapshot, 3, "submit"), location.href);
    assert.equal(capture("sign-in origin").nodes, null);
    location.href = path;
    window.origin = origin;

    join.onClick = () => {
        root.children = [];
        root.append(status(teams ? "Someone in the meeting should let you in soon" : "Asking to join…"));
    };
    assert.equal(apply(capture("ready"), 3, "submit"), true);
    capture("lobby");
    root.append(status(teams ? "You've joined the meeting" : "You're in the meeting"));
    capture("conflicting states");
    root.children.shift();
    capture("admitted");
}

provider("https://meet.google.com/abc-defg-hij", false);
provider("https://teams.microsoft.com/meet/123", true);
console.log(JSON.stringify({configuredName, trace}));
