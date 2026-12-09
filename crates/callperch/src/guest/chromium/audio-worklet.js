class CallperchPcm extends AudioWorkletProcessor {
    constructor({processorOptions: {limit, waitForSignal}}) {
        super();
        this.limit = limit;
        this.origin = null;
        this.cursor = 0;
        this.frames = [];
        this.heardSignal = !waitForSignal;
        this.port.onmessage = () => {
            const frames = this.frames;
            this.frames = [];
            this.port.postMessage({cursor: this.cursor, frames}, frames.map(frame => frame[1]));
        };
    }

    process([input], [output]) {
        const channel = input[0];
        // The silent output keeps the graph scheduled and gives us the native
        // render quantum length even when all live sources are disconnected.
        if (this.origin === null && !channel) return true;
        this.origin ??= currentFrame;
        const start = currentFrame - this.origin;
        const count = Math.min(output[0].length, this.limit - start);
        if (count <= 0) return true;
        this.cursor = start + count;
        // Drop newest on overflow. The cursor includes the dropped samples,
        // including a trailing loss when the consumer polls before audio resumes.
        if (!channel || channel.length < count || count > 256 || this.frames.length === 64) {
            return true;
        }
        const buffer = new ArrayBuffer(count * 2);
        const pcm = new DataView(buffer);
        let signal = false;
        for (let i = 0; i < count; ++i) {
            if (!Number.isFinite(channel[i])) return true;
            const sample = Math.max(-1, Math.min(1, channel[i]));
            const quantized = Math.round(sample * (sample < 0 ? 32768 : 32767));
            // Opus can produce one-count PCM residue for a silent sender.
            signal ||= Math.abs(quantized) > 2;
            pcm.setInt16(i * 2, quantized, true);
        }
        this.heardSignal ||= signal;
        if (!this.heardSignal) return true;
        this.frames.push([start, buffer]);
        return true;
    }
}

registerProcessor("callperch-pcm", CallperchPcm);
