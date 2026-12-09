// uPhonor web: the page side. Audio runs in public/worklet.js; this wires the microphone,
// WebMIDI and OPFS to it and mirrors the engine state in a Mithril view.
import m from 'mithril'

const STATES = ['empty', 'recording', 'playing', 'stopped', 'overdubbing']
const SCENES = ['empty', 'stored', 'current', 'pending']
const CONTROLLERS = ['generic', 'launchpad-x', 'launchpad-mk2', 'launchpad-s']
// Action codes, as in apps/web/src/lib.rs `action`.
const A = { toggle: 0, erase: 1, stopAll: 2, tap: 3, clear: 4, save: 5, latency: 6, sync: 7, scene: 8, sceneErase: 9, recKind: 10, refresh: 11 }
const PORTS = ['control_in', 'control_out', 'instrument_in', 'instrument_out'] as const
const base = import.meta.env.BASE_URL

type Loop = { state: number; kind: number; pending: boolean; len: number }
const S = {
  running: false,
  status: '',
  channels: 1,
  slots: 64,
  seconds: 120,
  controller: 0,
  rate: 48000,
  latency: 0,
  sync: true,
  midiRec: false,
  pulse: 0,
  loops: [] as Loop[],
  scenes: [] as number[],
  sel: { control_in: '', control_out: '', instrument_in: '', instrument_out: '' } as Record<string, string>,
}
let node: AudioWorkletNode | undefined
let midi: MIDIAccess | undefined
const enc = new TextEncoder()
const dec = new TextDecoder()

const act = (act: number, a = 0) => node?.port.postMessage({ act, a })

async function start() {
  try {
    const ctx = new AudioContext({ latencyHint: 'interactive' })
    const [wasm, stream] = await Promise.all([
      fetch(base + 'uphonor.wasm').then((r) => r.arrayBuffer()),
      // Processing would smear loops: echo cancellation even removes the playback.
      navigator.mediaDevices.getUserMedia({
        audio: { echoCancellation: false, noiseSuppression: false, autoGainControl: false, channelCount: S.channels },
      }),
      ctx.audioWorklet.addModule(base + 'worklet.js'),
    ])
    const inLatency = (stream.getAudioTracks()[0].getSettings() as { latency?: number }).latency ?? 0
    // A starting point only: browsers under-report, so calibrate by ear.
    S.latency = Math.round((ctx.baseLatency + (ctx.outputLatency || 0) + inLatency) * ctx.sampleRate)
    S.rate = ctx.sampleRate
    const { channels, slots, seconds, controller, latency } = S
    node = new AudioWorkletNode(ctx, 'uphonor', {
      outputChannelCount: [channels],
      processorOptions: { wasm, channels, slots, seconds, controller, latency },
    })
    node.port.onmessage = (e) => receive(e.data)
    ctx.createMediaStreamSource(stream).connect(node).connect(ctx.destination)
    S.running = true
    await ctx.resume()
  } catch (e) {
    S.status = `cannot start: ${e}`
  }
  m.redraw()
}

async function startMidi() {
  midi = await navigator.requestMIDIAccess({ sysex: true }).catch(() => navigator.requestMIDIAccess())
  // Guess the controller ports from their names.
  const lp = (p: MIDIPort) => /launchpad|lpx|lpmini/i.test(p.name ?? '') && !/daw/i.test(p.name ?? '')
  const ins = [...midi.inputs.values()]
  const outs = [...midi.outputs.values()]
  S.sel.control_in = ins.find(lp)?.id ?? ''
  S.sel.control_out = outs.find(lp)?.id ?? ''
  const name = ins.find(lp)?.name ?? ''
  S.controller = /mk2/i.test(name) ? 2 : /launchpad s|mini/i.test(name) ? 3 : name ? 1 : 0
  midi.onstatechange = () => m.redraw()
  bindMidi()
  m.redraw()
}

function bindMidi() {
  if (!midi) return
  for (const i of midi.inputs.values()) {
    const port = i.id === S.sel.control_in ? 0 : i.id === S.sel.instrument_in ? 1 : -1
    i.onmidimessage = port < 0 ? null : (e) => node?.port.postMessage({ port, midi: e.data })
  }
}

function sendMidi(b: Uint8Array) {
  for (let i = 0; i + 3 <= b.length; ) {
    const len = b[i + 1] | (b[i + 2] << 8)
    const out = midi?.outputs.get(b[i] ? S.sel.instrument_out : S.sel.control_out)
    try {
      out?.send(b.subarray(i + 3, i + 3 + len))
    } catch {
      // sysex without permission: the Launchpad stays out of programmer mode
    }
    i += 3 + len
  }
}

function receive(d: { events?: Uint32Array; midi?: Uint8Array; files?: [Uint8Array, Uint8Array<ArrayBuffer>][] }) {
  if (d.midi) sendMidi(d.midi)
  if (d.files) save(d.files)
  const e = d.events ?? new Uint32Array()
  for (let i = 0; i + 8 <= e.length; i += 8) {
    const [tag, a, b, c, f, , lo, hi] = e.subarray(i, i + 8)
    if (tag === 1) S.loops[a] = { state: b, kind: c, pending: !!(f & 1), len: lo + hi * 2 ** 32 }
    else if (tag === 2) S.pulse = a + b * 2 ** 32
    else if (tag === 3) S.scenes[a] = b
    else if (tag === 4) [S.sync, S.latency, S.midiRec] = [!!a, b, !!c]
    else if (tag === 5) S.status = `loop ${a + 1}: out of loop memory`
    else if (tag === 6) S.status = a ? 'saving…' : 'save failed'
    else if (tag === 7) S.status = a ? 'loaded' : 'load failed'
  }
  if (e.length) m.redraw()
}

// OPFS keeps two session directories and a `current` file naming the complete one, so a
// save that dies halfway leaves the previous session intact.
async function current(root: FileSystemDirectoryHandle) {
  const f = await root.getFileHandle('current').catch(() => null)
  return f ? (await f.getFile()).text() : ''
}

async function write(dir: FileSystemDirectoryHandle, path: string[], data: Uint8Array<ArrayBuffer> | string) {
  for (const p of path.slice(0, -1)) dir = await dir.getDirectoryHandle(p, { create: true })
  const w = await (await dir.getFileHandle(path[path.length - 1], { create: true })).createWritable()
  await w.write(data)
  await w.close()
}

async function save(files: [Uint8Array, Uint8Array<ArrayBuffer>][]) {
  try {
    const root = await navigator.storage.getDirectory()
    const old = await current(root)
    const next = old === 'session-a' ? 'session-b' : 'session-a'
    await root.removeEntry(next, { recursive: true }).catch(() => {})
    const dir = await root.getDirectoryHandle(next, { create: true })
    // Paths are "session/…"; drop that first part.
    for (const [p, d] of files) await write(dir, dec.decode(p).split('/').slice(1), d)
    await write(root, ['current'], next)
    if (old) await root.removeEntry(old, { recursive: true }).catch(() => {})
    S.status = 'saved'
  } catch (e) {
    S.status = `save failed: ${e}`
  }
  m.redraw()
}

async function load() {
  try {
    const root = await navigator.storage.getDirectory()
    const name = await current(root)
    if (!name) throw new Error('nothing saved yet')
    const files: [Uint8Array, Uint8Array][] = []
    const walk = async (d: FileSystemDirectoryHandle, path: string) => {
      for await (const [n, h] of d.entries()) {
        if (h instanceof FileSystemDirectoryHandle) await walk(h, `${path}/${n}`)
        else if (h instanceof FileSystemFileHandle)
          files.push([enc.encode(`${path}/${n}`), new Uint8Array(await (await h.getFile()).arrayBuffer())])
      }
    }
    await walk(await root.getDirectoryHandle(name), 'session')
    node?.port.postMessage({ files }, files.map((f) => f[1].buffer))
    S.status = 'loading…'
  } catch (e) {
    S.status = `load failed: ${e}`
  }
  m.redraw()
}

const num = (label: string, value: number, set: (v: number) => void) =>
  m('label', label, m('input[type=number]', { value, onchange: (e: Event) => set(+(e.target as HTMLInputElement).value) }))

const select = (label: string, value: string | number, opts: [string, string][], set: (v: string) => void) =>
  m(
    'label',
    label,
    m(
      'select',
      { onchange: (e: Event) => set((e.target as HTMLSelectElement).value) },
      opts.map(([v, t]) => m('option', { value: v, selected: v === String(value) }, t))
    )
  )

function setup() {
  return [
    num('channels ', S.channels, (v) => (S.channels = Math.min(Math.max(v, 1), 8))),
    num('slots ', S.slots, (v) => (S.slots = Math.max(v, 1))),
    num('memory (s) ', S.seconds, (v) => (S.seconds = Math.max(v, 1))),
    select('controller ', S.controller, CONTROLLERS.map((c, i) => [String(i), c]), (v) => (S.controller = +v)),
    m('button', { onclick: start }, 'Start'),
  ]
}

function midiPorts() {
  if (!midi) return m('button', { onclick: startMidi }, 'Enable MIDI')
  return PORTS.map((p) => {
    const ports = [...(p.endsWith('_in') ? midi!.inputs : midi!.outputs).values()] as MIDIPort[]
    const set = (v: string) => {
      S.sel[p] = v
      bindMidi()
      if (p === 'control_out') act(A.refresh)
    }
    return select(`${p} `, S.sel[p], [['', '—'], ...ports.map((x): [string, string] => [x.id, x.name ?? x.id])], set)
  })
}

function looper() {
  const secs = S.pulse / S.rate
  const erase = (e: MouseEvent) => e.shiftKey || e.button === 2
  return [
    m('.bar', [
      m('button', { onclick: () => act(A.stopAll) }, 'Stop all'),
      m('button', { onclick: () => act(A.tap) }, 'Tap'),
      m('button', { onclick: () => confirm('Erase every loop and scene?') && act(A.clear) }, 'Clear'),
      m('button', { onclick: () => act(A.save) }, 'Save'),
      m('button', { onclick: load }, 'Load'),
      m('label', m('input[type=checkbox]', { checked: S.sync, onchange: () => act(A.sync, +!S.sync) }), 'sync'),
      m('label', m('input[type=checkbox]', { checked: S.midiRec, onchange: () => act(A.recKind, +!S.midiRec) }), 'record MIDI'),
      num('latency (frames) ', S.latency, (v) => act(A.latency, Math.max(v, 0))),
      m('span', S.pulse ? `pulse ${secs.toFixed(2)} s` : 'no pulse'),
    ]),
    m('.bar', midiPorts()),
    m(
      '.scenes',
      Array.from({ length: 8 }, (_, i) =>
        m(`button.${SCENES[S.scenes[i] ?? 0]}`, { onclick: (e: MouseEvent) => act(erase(e) ? A.sceneErase : A.scene, i) }, `scene ${i + 1}`)
      )
    ),
    m(
      '.grid',
      Array.from({ length: S.slots }, (_, i) => {
        const l = S.loops[i]
        const label = `${i + 1}${l?.kind ? ' ♪' : ''}${l?.pending ? ' …' : ''}`
        return m(`button.${STATES[l?.state ?? 0]}`, {
          title: l?.len ? `${(l.len / S.rate).toFixed(2)} s` : 'empty',
          onclick: (e: MouseEvent) => act(erase(e) ? A.erase : A.toggle, i),
          oncontextmenu: (e: MouseEvent) => (e.preventDefault(), act(A.erase, i)),
        }, label)
      })
    ),
    m('p.hint', 'Click a pad to record / play / stop; shift-click or right-click erases.'),
  ]
}

m.mount(document.getElementById('app')!, {
  view: () => [m('h1', 'μPhonor'), S.running ? looper() : setup(), m('p.status', S.status)],
})
