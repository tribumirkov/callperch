const assert = require("node:assert/strict");
const {readFileSync} = require("node:fs");
const {join} = require("node:path");
const test = require("node:test");
const {runInNewContext} = require("node:vm");
const source = name => readFileSync(join(__dirname, name), "utf8");
const observeSource = source("account-observe.js") + "\n" + source("account-preparation.js") +
    "\n(...args) => observeAccountMeeting(...args, prepareTeamsMeeting)";

const expected = "fixture@example.test";
const meetUrl = "https://meet.google.com/abc-defg-hij";
const teamsUrl = "https://teams.live.com/v2/";
const request = {meetingId: "1234567890123", passcode: "fixture-pass"};

function fixture({provider = "meet", url = provider === "meet" ? meetUrl : teamsUrl} = {}) {
    const calls = [];
    const listeners = new Map();
    const window = new EventTarget();
    const add = window.addEventListener.bind(window);
    const remove = window.removeEventListener.bind(window);
    // Track capturing listeners explicitly so the provider event fixture follows
    // DOM dispatch order on Node versions with differing EventTarget behavior.
    window.addEventListener = (type, handler, capture) =>
        capture ? listeners.set(type, handler) : add(type, handler);
    window.removeEventListener = (type, handler, capture) =>
        capture ? listeners.delete(type) : remove(type, handler);
    window.top = window;
    window.navigation = new EventTarget();
    const state = {url, text: "", controls: [], inputs: [], links: [], menus: []};

    class Node {
        constructor(text, attributes = {}, options = {}) {
            this.innerText = text;
            this.attributes = attributes;
            this.href = attributes.href;
            this.id = attributes.id;
            this.dispatched = [];
            Object.assign(this, {isConnected: true}, options);
        }
        getAttribute(name) { return this.attributes[name] ?? null; }
        checkVisibility() { return this.isConnected && !this.hidden; }
        getBoundingClientRect() { return {width: 50}; }
        matches(selector) { return selector === ":disabled" && !!this.disabled; }
        closest() { return this.scope; }
        querySelectorAll() { return this.children || []; }
        contains(node) { return node.scope === this; }
        dispatchEvent(event) { this.dispatched.push([event.type, this.value]); }
        click() {
            const event = {
                target: this,
                preventDefault() { this.prevented = true; },
                stopImmediatePropagation() {},
            };
            listeners.get("click")?.(event);
            if (!event.prevented) {
                calls.push(this.innerText);
                this.action?.();
            }
        }
    }

    class Input extends Node {
        get value() { return this.currentValue || ""; }
        set value(value) { this.currentValue = value; }
    }

    const root = () => runInNewContext(observeSource, {
        Event, URL, window, HTMLInputElement: Input,
        location: {
            get href() { return state.url; },
            get origin() { return new URL(state.url).origin; },
        },
        document: {
            get body() { return {innerText: state.text}; },
            querySelectorAll(selector) {
                if (selector === "input") return state.inputs;
                if (selector.startsWith("a[")) return state.links;
                if (selector === '[data-tid="me-control-account-menu"]') return state.menus;
                return state.controls;
            },
        },
    });
    let observe = root();
    return {
        state, calls, window, Node, Input,
        reset: () => { observe = root(); },
        inspect: (preparation = null, submitted = false) =>
            observe(provider, url, expected, submitted, preparation),
    };
}

function meetAccount({state, Node}, name = expected, href = "https://accounts.google.com/SignOutOptions") {
    state.links = [new Node("", {"aria-label": `Google Account: Fixture (${name})`, href})];
}

function teamsAccount({state, Node}, email = expected) {
    state.menus = [new Node("", {id: "account-menu"}, {
        children: [new Node(email, {"data-tid": "me-control-email"})],
    })];
    return new Node("Account", {
        "data-tid": "me-control-avatar-trigger",
        "aria-label": `Account manager for ${expected}`,
        "aria-expanded": "true",
        "aria-controls": "account-menu",
    });
}

function teamsFixture() {
    const result = fixture({provider: "teams"});
    const {state, Node, Input} = result;
    const scope = new Node("Meeting ID form");
    const id = new Input("", {"aria-label": "Meeting ID"}, {scope});
    const code = new Input("", {"aria-label": "Passcode"}, {scope});
    const account = teamsAccount(result);
    const received = [];
    const staleJoin = new Node("Join now", {}, {hidden: true});
    const ready = () => {
        scope.isConnected = false;
        staleJoin.hidden = false;
        state.inputs = [];
        state.controls = [account, staleJoin];
    };
    const submit = new Node("Join meeting", {}, {scope, action() {
        received.push({meetingId: id.value, passcode: code.value});
        ready();
    }});
    const open = new Node("Join with a meeting ID", {}, {action() {
        state.controls = [account, submit, staleJoin];
        state.inputs = [id, code];
    }});
    state.controls = [account, open];
    return {...result, account, scope, id, code, submit, received, ready};
}

function prepare(room) {
    assert.equal(room.inspect(request), "wait");
    assert.equal(room.inspect(request), "wait");
    assert.equal(room.inspect(request), "form_submitted");
}

test("Meet verifies the exact selected Google account before clicking Join", () => {
    const room = fixture();
    const {state, Node, inspect, calls} = room;
    meetAccount(room, "FIXTURE@example.test");
    state.controls = [
        new Node("Join now", {"aria-label": "Join now with no microphone"}),
        new Node("Turn on camera"),
    ];
    assert.equal(inspect(), "join_requested");
    assert.deepEqual(calls, ["Join now"]);
    state.controls = [new Node("Leave call"), new Node("Camera")];
    assert.equal(inspect(null, true), "admitted");
});

test("Meet rejects matching body text, a different selected account, and a foreign account control", () => {
    for (const [name, href] of [
        [undefined, undefined],
        ["wrongfixture@example.test", undefined],
        [expected, "https://external.example.test/SignOutOptions"],
    ]) {
        const room = fixture();
        room.state.text = `Invite for ${expected}`;
        room.state.controls = [new room.Node("Join now")];
        if (name) meetAccount(room, name, href);
        assert.equal(room.inspect(), "identity_required");
        assert.deepEqual(room.calls, []);
    }
});

test("rejects a manual lobby or active call without an observed entry request", () => {
    for (const provider of ["meet", "teams"]) {
        const room = fixture({provider});
        if (provider === "meet") meetAccount(room);
        room.state.controls = [new room.Node("Leave"), new room.Node("People"), new room.Node("Share")];
        assert.notEqual(room.inspect(provider === "teams" ? request : null), "admitted");
        room.state.controls = [new room.Node("Leave")];
        room.state.text = "You're waiting in the lobby";
        assert.notEqual(room.inspect(provider === "teams" ? request : null), "lobby");
        assert.deepEqual(room.calls, []);
    }
});

test("Teams submits the exact numeric ID and separate passcode, then blocks a stale prejoin", () => {
    const room = teamsFixture();
    prepare(room);
    assert.deepEqual(room.id.dispatched, [["input", request.meetingId], ["change", request.meetingId]]);
    assert.deepEqual(room.code.dispatched, [["input", request.passcode], ["change", request.passcode]]);
    assert.deepEqual(room.received, [request]);
    assert.equal(room.inspect(), "room_unverified");
    room.state.controls = [new room.Node("Leave")];
    room.state.text = "You're waiting in the lobby";
    assert.equal(room.inspect(), "identity_required");
    room.state.text = "";
    room.state.controls.push(new room.Node("People 2"), new room.Node("Share"));
    assert.equal(room.inspect(), "identity_required");
    assert.deepEqual(room.calls, ["Join with a meeting ID", "Join meeting"]);
});

test("Teams ignores room-like labels, matching page text and unbound ID attributes", () => {
    const room = teamsFixture();
    prepare(room);
    room.state.text = `Meeting ID: ${request.meetingId}`;
    room.state.controls[1].attributes["data-meeting-id"] = request.meetingId;
    room.state.controls[1].attributes.title = room.state.text;
    room.state.controls.push(new room.Node("Continue without audio or video"));
    assert.equal(room.inspect(), "room_unverified");
    assert.deepEqual(room.calls, ["Join with a meeting ID", "Join meeting"]);
});

test("Teams rejects a preexisting prejoin and a wrong or changed meeting form", () => {
    const preexisting = teamsFixture();
    preexisting.ready();
    assert.equal(preexisting.inspect(request), "identity_required");
    assert.deepEqual(preexisting.calls, []);

    const conflicting = teamsFixture();
    assert.equal(conflicting.inspect(request), "wait");
    conflicting.state.controls.push(new conflicting.Node("Join now"));
    assert.equal(conflicting.inspect(request), "identity_required");
    assert.deepEqual(conflicting.received, []);

    for (const field of ["id", "code"]) {
        const room = teamsFixture();
        assert.equal(room.inspect(request), "wait");
        assert.equal(room.inspect(request), "wait");
        room[field].value = "9999999999999";
        assert.equal(room.inspect(request), "identity_required");
        assert.deepEqual(room.received, []);
    }
});

test("Teams distinguishes a Join now form submission from room entry", () => {
    const room = teamsFixture();
    room.submit.innerText = "Join now";
    prepare(room);
    assert.deepEqual(room.received, [request]);
    assert.equal(room.inspect(), "room_unverified");
    assert.deepEqual(room.calls, ["Join with a meeting ID", "Join now"]);
});

test("Teams checks the selected account again at prejoin and ignores unrelated matches", () => {
    const room = teamsFixture();
    prepare(room);
    room.state.text = expected;
    room.state.controls[0] = teamsAccount(room, "other@example.test");
    room.state.controls.push(new room.Node(expected));
    assert.equal(room.inspect(), "identity_required");
    assert.deepEqual(room.calls, ["Join with a meeting ID", "Join meeting"]);
});

test("Teams opens the exact account menu and waits for its selected email", () => {
    const room = teamsFixture();
    room.account.attributes["aria-expanded"] = "false";
    assert.equal(room.inspect(request), "wait");
    assert.deepEqual(room.calls, ["Account"]);
    assert.equal(room.inspect(request), "wait");
    assert.deepEqual(room.calls, ["Account"]);
    room.account.attributes["aria-expanded"] = "true";
    prepare(room);
    assert.equal(room.inspect(), "room_unverified");
});

test("Teams accepts an expanded selected-account menu only when linked and unambiguous", () => {
    for (const [id, emails, expectedDecision] of [
        ["account-menu", [expected], "room_unverified"],
        ["other-menu", [expected], "identity_required"],
        ["account-menu", ["other@example.test", expected], "identity_required"],
    ]) {
        const room = teamsFixture();
        prepare(room);
        const {Node, state} = room;
        state.controls[0] = new Node("Account", {
            "data-tid": "me-control-avatar-trigger", "aria-label": "Account manager for Fixture",
            "aria-expanded": "true", "aria-controls": "account-menu",
        });
        state.menus = [new Node("", {id}, {
            children: emails.map(email => new Node(email, {"data-tid": "me-control-email"})),
        })];
        assert.equal(room.inspect(), expectedDecision);
    }
});

test("Teams rejects redirects, stale preparation in a replacement document, and fresh lookalike tabs", () => {
    const redirect = teamsFixture();
    prepare(redirect);
    redirect.state.url = teamsUrl + "?room=wrong";
    assert.equal(redirect.inspect(), "unsupported_navigation");
    redirect.window.navigation.dispatchEvent(new Event("navigate"));
    redirect.state.url = teamsUrl;
    assert.equal(redirect.inspect(), "unsupported_navigation");

    const stale = teamsFixture();
    prepare(stale);
    stale.reset();
    assert.equal(stale.inspect(), "unsupported_navigation");

    const other = teamsFixture();
    other.ready();
    assert.equal(other.inspect(), "unsupported_navigation");
    assert.equal(other.inspect(null, true), "unsupported_navigation");
    assert.deepEqual(other.calls, []);
});

test("refuses sign-in and cross-origin redirects before inspecting controls", () => {
    const room = fixture();
    meetAccount(room);
    room.state.controls = [new room.Node("Join now")];
    room.state.url = "https://accounts.google.com/signin";
    assert.equal(room.inspect(), "identity_required");
    room.state.url = "https://external.example.test/";
    assert.equal(room.inspect(), "unsupported_navigation");
    assert.deepEqual(room.calls, []);
});

test("waits with active devices or ambiguous join controls and refuses a guest name form", () => {
    const room = fixture();
    meetAccount(room);
    room.state.controls = [new room.Node("Join now"), new room.Node("Turn off camera")];
    assert.equal(room.inspect(), "prejoin");
    room.state.controls.push(new room.Node("Ask to join"));
    assert.equal(room.inspect(), "wait");
    room.state.inputs = [new room.Input("", {}, {placeholder: "Your name"})];
    assert.equal(room.inspect(), "identity_required");
    assert.deepEqual(room.calls, []);
});
