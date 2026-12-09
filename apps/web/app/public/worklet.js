// uPhonor's AudioWorkletProcessor: runs the wasm engine one render quantum at a time and
// posts events, MIDI out and finished saves to the page. See apps/web/src/lib.rs.
class UPhonor extends AudioWorkletProcessor {
  constructor(o) {
    super()
    const { wasm, channels, slots, seconds, controller, latency } = o.processorOptions
    this.x = new WebAssembly.Instance(new WebAssembly.Module(wasm), {}).exports
    this.w = this.x.init(sampleRate, channels, slots, seconds, controller)
    this.ch = channels
    this.x.act(this.w, 6, latency)
    this.port.onmessage = (e) => this.message(e.data)
  }

  // Views go stale when wasm memory grows, so make a fresh one per use.
  mem(T, ptr, len) {
    return new T(this.x.memory.buffer, ptr, len)
  }

  message(m) {
    const { x, w } = this
    if (m.midi) x.midi(w, m.port, m.midi[0] ?? 0, m.midi[1] ?? 0, m.midi[2] ?? 0, m.midi.length)
    else if (m.act !== undefined) x.act(w, m.act, m.a ?? 0)
    else if (m.files) {
      // [path bytes, data bytes] pairs: no TextEncoder in worklets, so the page encodes.
      for (const [p, d] of m.files) {
        const s = this.mem(Uint8Array, x.scratch(w, p.length + d.length), p.length + d.length)
        s.set(p)
        s.set(d, p.length)
        x.file_put(w, p.length)
      }
      if (!x.load(w)) this.port.postMessage({ events: new Uint32Array([7, 0, 0, 0, 0, 0, 0, 0]) })
    }
  }

  process(inputs, outputs) {
    const { x, w } = this
    const inp = inputs[0]
    const out = outputs[0]
    const n = out[0].length
    for (let c = 0; c < this.ch; c++) {
      const d = this.mem(Float32Array, x.input(w, c), n)
      if (inp.length) d.set(inp[c % inp.length])
      else d.fill(0)
    }
    x.process(w, n)
    for (let c = 0; c < out.length; c++) out[c].set(this.mem(Float32Array, x.output(w, c % this.ch), n))

    const msg = {}
    const transfer = []
    if (x.events_len(w)) msg.events = this.mem(Uint32Array, x.events(w), x.events_len(w)).slice()
    if (x.midi_out_len(w)) msg.midi = this.mem(Uint8Array, x.midi_out(w), x.midi_out_len(w)).slice()
    const nf = x.saved_files(w)
    if (nf) {
      msg.files = []
      for (let i = 0; i < nf; i++) {
        const p = this.mem(Uint8Array, x.file_path(w, i), x.file_path_len(w, i)).slice()
        const d = this.mem(Uint8Array, x.file_data(w, i), x.file_data_len(w, i)).slice()
        msg.files.push([p, d])
        transfer.push(d.buffer)
      }
      x.files_clear(w)
    }
    if (msg.events || msg.midi || msg.files) this.port.postMessage(msg, transfer)
    return true
  }
}

registerProcessor('uphonor', UPhonor)
