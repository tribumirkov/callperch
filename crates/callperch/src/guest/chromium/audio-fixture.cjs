const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");
const path = "https://meet.google.com/abc-defg-hij";
const hook = fs.readFileSync(__dirname + "/audio.js", "utf8");
const processor = fs.readFileSync(__dirname + "/audio-worklet.js", "utf8");

function fixture(rate = 24000) {
    class Events {
        listeners = new Map();
        addEventListener(name, fn) {
            if (!this.listeners.has(name)) this.listeners.set(name, new Set());
            this.listeners.get(name).add(fn);
        }
        removeEventListener(name, fn) { this.listeners.get(name)?.delete(fn); }
        emit(name, event) {
            for (const fn of [...(this.listeners.get(name) ?? [])]) fn(event);
        }
    }

    class Peer extends Events {
        receivers = [];
        getReceivers() { return this.receivers; }
    }

    class Receiver {
        constructor(track) { this.incoming = track; }
        get track() { return this.incoming; }
    }

    class TrackEvent {
        constructor(receiver, isTrusted) {
            this.incoming = receiver;
            this.isTrusted = isTrusted;
        }
        get receiver() { return this.incoming; }
    }

    const sources = new Set();
    let context;
    let node;
    let audioWorklet;
    let opened = 0;
    let revoked = 0;
    let active = false;

    class Context extends Events {
        constructor(options) {
            super();
            assert.equal(options.sampleRate, 24000);
            this.sampleRate = rate;
            this.state = "suspended";
            this.destination = {};
            this.audioWorklet = {
                async addModule(source) {
                    audioWorklet = vm.createContext({
                        AudioWorkletProcessor: class { port = {}; },
                        registerProcessor(name, worklet) {
                            assert.equal(name, "callperch-pcm");
                            audioWorklet.Worklet = worklet;
                        },
                    });
                    vm.runInContext(source, audioWorklet);
                },
            };
            context = this;
        }
        async resume() {
            assert.equal(active, true, "resume must run before the first asynchronous yield");
            this.state = "running";
        }
        async close() { this.state = "closed"; }
        createMediaStreamSource(stream) {
            const [track] = stream.tracks;
            return {
                connect(target) {
                    assert.equal(target, node);
                    sources.add(track);
                },
                disconnect() { sources.delete(track); },
            };
        }
    }

    class Worklet extends Events {
        constructor(ctx, name, options) {
            super();
            assert.equal(ctx, context);
            assert.equal(name, "callperch-pcm");
            assert.equal(options.channelCount, 1);
            assert.equal(options.channelCountMode, "explicit");
            const worker = new audioWorklet.Worklet(options);
            this.render = (at, samples, length) => {
                audioWorklet.currentFrame = at;
                worker.process([samples ? [samples] : []], [[new Float32Array(length)]]);
            };
            worker.port.postMessage = data => this.port.onmessage({data});
            this.port = {
                postMessage: () => worker.port.onmessage(),
                close: () => { this.port.onmessage = null; },
            };
            node = this;
        }
        connect(destination) { assert.equal(destination, context.destination); }
        disconnect() {}
    }

    const window = new Events();
    const location = {href: path};
    Object.assign(window, {
        top: window, navigation: new Events(), EventTarget: Events,
        RTCPeerConnection: Peer, RTCTrackEvent: TrackEvent, RTCRtpReceiver: Receiver,
        AudioContext: Context, AudioWorkletNode: Worklet, Uint8Array,
        Blob: class { constructor([source]) { this.source = source; } },
        MediaStream: class { constructor(tracks) { this.tracks = tracks; } },
    });
    vm.runInNewContext(`${hook}(path, "fixture-key", processor)`, {
        window, location, path, processor,
        URL: {
            createObjectURL(blob) { opened++; return blob.source; },
            revokeObjectURL() { revoked++; },
        },
        document: {
            createElement(tag) {
                assert.equal(tag, "audio");
                return {
                    async play() {
                        assert.equal(this.muted, true);
                        assert.equal(this.srcObject.tracks.length, 1);
                    },
                    pause() {},
                };
            },
        },
    });
    return {
        window, sources, location,
        control(...args) {
            active = args[0] === "start";
            try {
                return window.__callperchAudio("fixture-key", ...args);
            } finally {
                active = false;
            }
        },
        get context() { return context; },
        get blobs() { return [opened, revoked]; },
        render(at, samples) {
            node.render(at, sources.size ? samples : null, samples.length);
        },
        receive(peer, track, trusted = true, registered = true) {
            const receiver = new Receiver(track);
            if (registered) peer.receivers.push(receiver);
            peer.emit("track", new TrackEvent(receiver, trusted));
        },
        track(kind = "audio") {
            return Object.assign(new Events(), {kind, readyState: "live", muted: false});
        },
    };
}

(async () => {
    const f = fixture();
    const peer = new f.window.RTCPeerConnection();
    const remote = f.track();
    const mic = f.track();
    const tone = [-1, 0, 0.5, 1];

    // Sender-only, synthetic track events, and unregistered receivers cannot
    // cause a graph attachment, even with live local microphone samples.
    peer.getSenders = () => [{track: mic}];
    f.receive(peer, mic, false);
    f.receive(peer, mic, true, false);
    f.receive(peer, f.track("video"));

    assert.equal(f.window.__callperchAudio("wrong-key", "start", path, 1000), null);
    assert.equal(await f.control("read"), null);
    assert.equal(f.context, undefined);
    assert.equal(await f.control("start", path, 1000), true);
    assert.deepEqual(f.blobs, [1, 1]);
    f.render(0, tone);
    const micOnly = await f.control("read");
    assert.equal(micOnly.cursor, 0);
    assert.equal(micOnly.frames.length, 0);

    const lateTrack = f.track();
    f.receive(peer, lateTrack);
    assert.deepEqual([...f.sources], [lateTrack]);
    lateTrack.readyState = "ended";
    lateTrack.emit("ended");
    assert.equal(f.sources.size, 0);
    f.window.emit("pagehide");

    const waiting = fixture();
    const waitingPeer = new waiting.window.RTCPeerConnection();
    waiting.receive(waitingPeer, remote);
    assert.equal(waiting.context, undefined);
    assert.equal(waiting.sources.size, 0);
    assert.equal(await waiting.control("start", path, 1000), true);
    assert.deepEqual([...waiting.sources], [remote]);
    for (let i = 0; i < 70; i++) waiting.render(100 + i * 4, tone);
    const overflow = await waiting.control("read");
    assert.equal(overflow.cursor, 280);
    assert.equal(overflow.frames.length, 64);
    assert.equal(overflow.frames[0][1], "008000000040ff7f");
    remote.muted = true;
    remote.emit("mute");
    assert.equal(waiting.sources.size, 0);
    waiting.render(380, tone);
    const muted = await waiting.control("read");
    assert.equal(muted.cursor, 284);
    assert.equal(muted.frames.length, 0);
    remote.muted = false;
    remote.emit("unmute");
    waiting.render(384, tone);
    const resumed = await waiting.control("read");
    assert.equal(resumed.frames[0][0], 284);

    waiting.window.navigation.emit("navigate");
    assert.equal(await waiting.control("read"), null);
    assert.equal(waiting.context.state, "closed");
    assert.equal(waiting.sources.size, 0);

    for (const signal of ["suspended", "closed", "pagehide"]) {
        const lifecycle = fixture();
        assert.equal(await lifecycle.control("start", path, 1000), true);
        if (signal === "pagehide") lifecycle.window.emit(signal);
        else {
            lifecycle.context.state = signal;
            lifecycle.context.emit("statechange");
        }
        assert.equal(await lifecycle.control("read"), null);
        assert.equal(await lifecycle.control("start", path, 1000), false);
    }

    const bounded = fixture();
    const boundedPeer = new bounded.window.RTCPeerConnection();
    bounded.receive(boundedPeer, bounded.track());
    assert.equal(await bounded.control("start", path, 3), true);
    bounded.render(0, tone);
    bounded.render(4, tone);
    const limited = await bounded.control("read");
    assert.equal(limited.cursor, 3);
    assert.equal(limited.frames.length, 1);
    assert.equal(limited.frames[0][1], "008000000040");

    const unsupported = fixture(48000);
    assert.equal(await unsupported.control("start", path, 1000), false);
    assert.equal(unsupported.context.state, "closed");
    assert.deepEqual(unsupported.blobs, [0, 0]);
    process.stdout.write(JSON.stringify({micOnly, overflow, muted, resumed}));
})().catch(error => {
    process.stderr.write(String(error));
    process.exitCode = 1;
});
