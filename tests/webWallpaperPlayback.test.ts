import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { expect, it, vi } from 'vitest';

const preload = readFileSync(new URL('../src-tauri/src/web-wallpaper-playback.js', import.meta.url), 'utf8');

function page(authenticate = true, opts: { rawWindow?: boolean; realDate?: boolean; withEvent?: boolean; injectedToken?: string; withPreExistingShadow?: boolean; withPreExistingClosedShadow?: boolean; withWebkitAudioContext?: boolean; audioContextState?: string; withPreExistingIframe?: boolean; nullDocumentElement?: boolean; withIdleCallback?: boolean; audioContextStateAccessor?: 'readable' | 'throwing'; observerCtorThrows?: number; observerObserveThrows?: number; throwingDocumentElementGetter?: boolean; volumeNonConfigurable?: boolean; volumeDescriptorThrows?: boolean; setTimeoutThrows?: boolean } = {}) {
  const pending = new Map<number, (time: number) => void>();
  let next = 0;
  // Fake NamedNodeMap (round-25): the preload wraps a tracked element's OWN
  // attributes-map methods (setNamedItem/removeNamedItem/setNamedItemNS/
  // removeNamedItemNS) at track time — without a real map on the fakes those
  // wraps never installed. The map delegates to the owner's _named* NATIVE
  // helpers below (own storage), never to the preload-wrapped attribute
  // methods, so only the map wrap itself can clear a deferred play.
  type FakeAttrLike = { name: string; value: string; ownerElement?: unknown; namespace?: string | null };
  type NamedNodeMapOwner = {
    _namedSetItem(attr: FakeAttrLike): unknown;
    _namedRemoveItem(name: string): unknown;
    _namedSetItemNS(ns: string | null, attr: FakeAttrLike): unknown;
    _namedRemoveItemNS(ns: string | null, name: string): unknown;
    _namedGetItem(name: string): unknown;
    _namedGetItemNS(ns: string | null, name: string): unknown;
    _namedLength(): number;
    _namedItem(index: number): unknown;
  };
  class FakeNamedNodeMap {
    constructor(private readonly owner: NamedNodeMapOwner) {}
    setNamedItem(attr: FakeAttrLike) { return this.owner._namedSetItem(attr); }
    removeNamedItem(name: string) { return this.owner._namedRemoveItem(name); }
    setNamedItemNS(ns: string | null, attr: FakeAttrLike) { return this.owner._namedSetItemNS(ns, attr); }
    removeNamedItemNS(ns: string | null, name: string) { return this.owner._namedRemoveItemNS(ns, name); }
    getNamedItem(name: string) { return this.owner._namedGetItem(name); }
    getNamedItemNS(ns: string | null, name: string) { return this.owner._namedGetItemNS(ns, name); }
    get length() { return this.owner._namedLength(); }
    item(index: number) { return this.owner._namedItem(index) ?? null; }
  }
  // Native Attr value write (round-26 fake fidelity): a real string-form
  // setAttribute updates an attached Attr node's INTERNAL value without
  // invoking the JS `value` setter. Routing the fake's native setters
  // through `prevNode.value = …` dispatched through the preload's WRAPPED
  // Attr.prototype setter, whose trap cleared the deferred play and masked
  // a deleted media/source string-set wrap. Updating the backing store
  // directly (FakeAttr._setValueNative) leaves the media/source wraps as
  // the ONLY clearers on the string-set path. Plain-object nodes have no
  // native slot and invoke no trap either way.
  function nativeAttrValueSet(node: unknown, value: string) {
    try {
      const n = node as { _setValueNative?: (v: string) => void; value?: string };
      if (typeof n._setValueNative === 'function') n._setValueNative(String(value));
      else n.value = String(value);
    } catch {}
  }
  class Media extends EventTarget {
    paused = true;
    ended = false;
    // Round-47 #93: the fake's native play() records the element's
    // currentTime AT CALL TIME (before any state flip), so a leg can
    // assert SEEK-ORDER — the ended-restart thaw must seek to 0 BEFORE
    // play() reaches the native, not merely end at currentTime 0 after.
    currentTime = 0;
    playCurrentTimes: number[] = [];
    // Real Element.isConnected (round-21 #98): the in-document fixtures
    // start connected; detached/pool legs flip it to false to simulate
    // SPA removal / never-connected pool voices. Without the field the
    // preload's everConnected/prune branches (which key off
    // `isConnected === true/false`) could never execute faithfully.
    isConnected = true;
    // Real element tagName: the playing fixture is a <video>, the idle
    // fixture is promoted to <audio> below (harness selector fidelity).
    tagName = 'VIDEO';
    // Child list + descendant query + own animations (round-26): without
    // these, track-time <source>-child discovery (element.querySelectorAll
    // ('source') / element.children in wrapChildSourceAttrMaps) and the
    // detached-park collection legs (el.getAnimations() /
    // el.querySelectorAll('*') in collectAnimations; el.querySelectorAll
    // ('svg') in collectSmilSvgs) were unreachable on the media fakes.
    children: unknown[] = [];
    animations: Array<{ id?: string; playState: string; playbackRate: number; pause(): void; play(): void }> = [];
    getAnimations() { return this.animations; }
    querySelectorAll(selector?: string) {
      const descendants: unknown[] = [];
      const seen = new Set<unknown>();
      const walk = (node: unknown): void => {
        if (!node || (typeof node !== 'object' && typeof node !== 'function') || seen.has(node)) return;
        seen.add(node);
        descendants.push(node);
        try {
          const kids = (node as { children?: unknown }).children;
          if (Array.isArray(kids)) for (const kid of kids) walk(kid);
        } catch {}
      };
      for (const child of this.children) walk(child);
      if (typeof selector === 'string' && selector.includes('source')) {
        return descendants.filter((el) => (el as { tagName?: unknown }).tagName === 'SOURCE' || (el as { localName?: unknown }).localName === 'source' || (el as { nodeName?: unknown }).nodeName === 'SOURCE');
      }
      if (typeof selector === 'string' && selector.includes('svg')) {
        return descendants.filter((el) => String((el as { tagName?: unknown }).tagName ?? '').toLowerCase() === 'svg' || (el as { localName?: unknown }).localName === 'svg');
      }
      if (typeof selector === 'string' && (selector.includes('video') || selector.includes('audio'))) {
        const wantVideo = selector.includes('video');
        const wantAudio = selector.includes('audio');
        return descendants.filter((el) => el instanceof Media && ((wantVideo && el.tagName === 'VIDEO') || (wantAudio && el.tagName === 'AUDIO')));
      }
      return descendants;
    }
    private level = 1;
    private rateLevel = 1;
    get volume() { return this.level; }
    // Real HTMLMediaElement volume is a restricted double [0, 1]: assigning
    // outside throws IndexSizeError. The preload's volume trap DELEGATES
    // out-of-range assignments to this native setter expecting the throw —
    // a permissive fake here would silently accept them and the delegation
    // leg below could never prove the throw propagates.
    set volume(value: number) {
      if (!(value >= 0 && value <= 1)) {
        throw new DOMException(`Failed to set the 'volume' property on 'HTMLMediaElement': The volume provided (${value}) is outside the range [0, 1].`, 'IndexSizeError');
      }
      this.level = value;
    }
    // The preload reads the prototype descriptor for playbackRate, so the
    // mock must expose a real accessor (not just an own field) for the
    // native-setter branch in syncRate to be exercised.
    get playbackRate() { return this.rateLevel; }
    set playbackRate(value) { this.rateLevel = value; }
    // Real prototype accessors/methods the preload wraps for reset
    // handling: a `src` assignment and `load()` both reset the resource
    // (the preload discards a paused deferred play for the old one, and
    // the native load empties it). Without them on the prototype the
    // preload's wrap branches are skipped entirely in this harness.
    private srcLevel = '';
    get src() { return this.srcLevel; }
    set src(value: string) { this.srcLevel = String(value); }
    // `srcObject` is the OTHER resource-reflecting IDL attribute: the
    // preload wraps its prototype setter exactly like `src`'s, so the mock
    // needs a real prototype accessor for that branch to execute at all.
    private srcObjectLevel: unknown = null;
    get srcObject() { return this.srcObjectLevel; }
    set srcObject(value: unknown) { this.srcObjectLevel = value; }
    // Attribute-path resource resets: setAttribute('src', …) /
    // removeAttribute('src') bypass the IDL setters in a real browser, and
    // the preload intercepts them on the prototype — so they must exist
    // here (and reflect into src) for those branches to execute.
    private attrs = new Map<string, string>();
    setAttribute(name: string, value: string) {
      const key = String(name).toLowerCase();
      // String-form set UPDATES any attached Attr node IN PLACE (real
      // DOM: the same Attr node stays associated, its value changes —
      // round-24 #98 fake-fidelity fix; the old detach behaviour made
      // removeAttributeNode(old) throw after a string set, which no
      // browser does). Round-34: with NO node attached yet the string
      // set CREATES one (real DOM associates an Attr for a first set),
      // so node-form presence probes (getAttributeNodeNS) see a
      // string-seeded attribute as present — without it a present
      // removal read absent and its throw wrongly survived.
      const prevNode = this.attrNodes.get(key) as { value?: string } | undefined;
      if (prevNode) nativeAttrValueSet(prevNode, value);
      else { const seededNode = new FakeAttr(key, String(value)); seededNode.ownerElement = this; this.attrNodes.set(key, seededNode); }
      this.attrs.set(key, String(value));
      if (key === 'src') this.srcLevel = String(value);
    }
    getAttribute(name: string) {
      const key = String(name).toLowerCase();
      return this.attrs.has(key) ? this.attrs.get(key)! : null;
    }
    // Presence probes (round-31 #22): the preload's attributePresence
    // prefers hasAttribute/hasAttributeNS, then getAttributeNS — without
    // these on the fakes the NS branch fell back to "assumed present" for
    // foreign namespaces and absence legs could never execute. NS arg
    // order is (namespace, name): swapping them must miss, pinned below.
    hasAttribute(name: string) {
      return this.attrs.has(String(name).toLowerCase());
    }
    hasAttributeNS(namespace: string | null, name: string) {
      // Round-36 #20: NS getters take the LOCAL name VERBATIM — real DOM
      // get/hasAttributeNS(ns, 'xlink:href') looks up localName
      // 'xlink:href' and MISSES an attribute stored as local 'href' in
      // that namespace. Stripping the prefix here made prefixed probes
      // falsely hit (inverting presence-based discard legs).
      const key = String(name).toLowerCase();
      const ns = namespace ? String(namespace) : null;
      return ns !== null ? this.nsAttrs.has(`${ns}|${key}`) : this.attrs.has(key);
    }
    getAttributeNS(namespace: string | null, name: string) {
      const key = String(name).toLowerCase();
      const ns = namespace ? String(namespace) : null;
      if (ns !== null) return this.nsAttrs.has(`${ns}|${key}`) ? this.nsAttrs.get(`${ns}|${key}`)! : null;
      return this.attrs.has(key) ? this.attrs.get(key)! : null;
    }
    // Node-form presence probe (round-33): the preload's
    // `attributeNodeRemovalChanges` prefers getAttributeNodeNS
    // (namespace, name) != null where the engine exposes it — without
    // this on the fakes the probe fell back to the hasAttributeNS
    // chain and the NodeNS absent-remove legs could not pin the
    // node-probe path (or its arg order).
    getAttributeNodeNS(namespace: string | null, name: string) {
      // Round-37 #21: LOCAL name VERBATIM (no prefix strip) — a prefixed
      // probe ('xlink:src') MISSES an attribute stored as local 'src',
      // exactly like get/hasAttributeNS (round-36 #20). Stripping here
      // made prefixed node probes falsely hit.
      const key = String(name).toLowerCase();
      const ns = namespace ? String(namespace) : null;
      if (ns !== null) return this.nsAttrNodes.get(`${ns}|${key}`) ?? null;
      return this.attrNodes.get(key) ?? null;
    }
    removeAttribute(name: string) {
      const key = String(name).toLowerCase();
      const prevNode = this.attrNodes.get(key);
      if (prevNode) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} this.attrNodes.delete(key); }
      this.attrs.delete(key);
      if (key === 'src') this.srcLevel = '';
    }
    // Node-form attribute resets (the preload wraps both on the prototype):
    // setAttributeNode reflects into src like setAttribute; both return
    // the replaced/removed Attr-shaped node or null like the real API.
    // Attachment is tracked by IDENTITY like the real DOM: reusing an
    // Attr already owned by another element THROWS (in use), and removing
    // a node that is not the attached one THROWS (not associated) — the
    // permissive fake previously accepted impossible sequences (remove a
    // never-attached or foreign Attr and watch state change) that no
    // browser would perform.
    private attrNodes = new Map<string, unknown>();
    setAttributeNode(attr: { name: string; value: string; ownerElement?: unknown }) {
      const key = String(attr.name).toLowerCase();
      if (attr.ownerElement != null && attr.ownerElement !== this) {
        throw new Error(`Failed to execute 'setAttributeNode' on 'Element': attribute '${key}' is already in use`);
      }
      // Real DOM returns the REPLACED Attr node itself (identity), or null
      // when no node was attached for the name — not a synthesized copy.
      const prevNode = this.attrNodes.get(key);
      if (prevNode && prevNode !== attr) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} }
      this.attrNodes.set(key, attr);
      try { attr.ownerElement = this; } catch {}
      this.attrs.set(key, String(attr.value));
      if (key === 'src') this.srcLevel = String(attr.value);
      return prevNode ?? null;
    }
    removeAttributeNode(attr: { name: string; value?: string; ownerElement?: unknown }) {
      const key = String(attr.name).toLowerCase();
      if ((attr.ownerElement != null && attr.ownerElement !== this) || this.attrNodes.get(key) !== attr) {
        // Round-51 #93: real removeAttributeNode removes ANY associated
        // node by identity, foreign-namespace ones included (they live
        // in nsAttrNodes): detach WITHOUT touching the null-ns store or
        // the reflected src level.
        for (const [nsKey, nsNode] of this.nsAttrNodes) {
          if (nsNode === attr) {
            this.nsAttrNodes.delete(nsKey);
            try { attr.ownerElement = null; } catch {}
            this.nsAttrs.delete(nsKey);
            return attr;
          }
        }
        throw new Error(`Failed to execute 'removeAttributeNode' on 'Element': attribute '${key}' is not associated with this element`);
      }
      this.attrNodes.delete(key);
      try { attr.ownerElement = null; } catch {}
      this.attrs.delete(key);
      if (key === 'src') this.srcLevel = '';
      return attr;
    }
    // toggleAttribute + the attributes NamedNodeMap (round-25): real
    // prototype surfaces the preload wraps (toggleAttribute on the media
    // prototype; the map methods on the tracked element's own map). Both
    // operate on the native storage above directly — routing through the
    // wrapped set/removeAttribute methods would mask a deleted wrap.
    private attrMapInstance: FakeNamedNodeMap | null = null;
    get attributes() {
      if (!this.attrMapInstance) this.attrMapInstance = new FakeNamedNodeMap(this);
      return this.attrMapInstance;
    }
    toggleAttribute(name: string, force?: boolean) {
      const key = String(name).toLowerCase();
      const present = this.attrs.has(key);
      const want = force === undefined ? !present : Boolean(force);
      if (want && !present) {
        { const seededNode = new FakeAttr(key, ''); seededNode.ownerElement = this; this.attrNodes.set(key, seededNode); }
        this.attrs.set(key, '');
        if (key === 'src') this.srcLevel = '';
      } else if (!want && present) {
        const prevNode = this.attrNodes.get(key);
        if (prevNode) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} this.attrNodes.delete(key); }
        this.attrs.delete(key);
        if (key === 'src') this.srcLevel = '';
      }
      return want;
    }
    _namedSetItem(attr: FakeAttrLike) {
      const key = String(attr.name).toLowerCase().split(':').pop()!;
      if (attr.ownerElement != null && attr.ownerElement !== this) {
        throw new Error(`Failed to execute 'setNamedItem' on 'Element': attribute '${key}' is already in use`);
      }
      const prevNode = this.attrNodes.get(key);
      if (prevNode && prevNode !== attr) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} }
      this.attrNodes.set(key, attr);
      try { attr.ownerElement = this; } catch {}
      this.attrs.set(key, String(attr.value));
      if (key === 'src') this.srcLevel = String(attr.value);
      return prevNode ?? null;
    }
    _namedRemoveItem(name: string) {
      const key = String(name).toLowerCase().split(':').pop()!;
      const node = this.attrNodes.get(key) as FakeAttrLike | undefined;
      if (!node) throw new Error(`Failed to execute 'removeNamedItem' on 'Element': attribute '${key}' is not found`);
      this.attrNodes.delete(key);
      try { node.ownerElement = null; } catch {}
      this.attrs.delete(key);
      if (key === 'src') this.srcLevel = '';
      return node;
    }
    _namedSetItemNS(namespace: string | null, attr: FakeAttrLike) {
      const ns = namespace ? String(namespace) : null;
      const attrNs = attr.namespace ? String(attr.namespace) : null;
      if (attrNs !== ns) throw new Error(`Failed to execute 'setNamedItemNS' on 'Element': attribute namespace mismatch`);
      if (ns !== null) {
        const key = String(attr.name).toLowerCase().split(':').pop()!;
        // Round-35: the foreign-ns branch checks in-use like the
        // null-ns branch (_namedSetItem) — reusing an Attr owned by
        // another element throws instead of silently re-attaching.
        if (attr.ownerElement != null && attr.ownerElement !== this) {
          throw new Error(`Failed to execute 'setNamedItemNS' on 'Element': attribute '${key}' is already in use`);
        }
        const nsKey = `${ns}|${key}`;
        const prevNode = this.nsAttrNodes.get(nsKey);
        if (prevNode && prevNode !== attr) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} }
        this.nsAttrNodes.set(nsKey, attr);
        try { attr.ownerElement = this; } catch {}
        this.nsAttrs.set(nsKey, String(attr.value));
        return prevNode ?? null;
      }
      return this._namedSetItem(attr);
    }
    _namedRemoveItemNS(namespace: string | null, name: string) {
      // Round-37 #21: LOCAL name VERBATIM in BOTH branches — a prefixed
      // removal ('xlink:src') misses the stored local 'src' and throws
      // not-found. The null branch is implemented natively here (own
      // verbatim key) instead of delegating to _namedRemoveItem, whose
      // qualified-name strip would falsely hit.
      const ns = namespace ? String(namespace) : null;
      const key = String(name).toLowerCase();
      if (ns !== null) {
        const nsKey = `${ns}|${key}`;
        const node = this.nsAttrNodes.get(nsKey);
        if (!node) throw new Error(`Failed to execute 'removeNamedItemNS' on 'Element': attribute '${key}' is not found`);
        this.nsAttrNodes.delete(nsKey);
        try { (node as { ownerElement?: unknown }).ownerElement = null; } catch {}
        this.nsAttrs.delete(nsKey);
        return node;
      }
      const node = this.attrNodes.get(key) as FakeAttrLike | undefined;
      if (!node) throw new Error(`Failed to execute 'removeNamedItemNS' on 'Element': attribute '${key}' is not found`);
      this.attrNodes.delete(key);
      try { node.ownerElement = null; } catch {}
      this.attrs.delete(key);
      if (key === 'src') this.srcLevel = '';
      return node;
    }
    _namedGetItem(name: string) {
      return this.attrNodes.get(String(name).toLowerCase().split(':').pop()!) ?? null;
    }
    _namedGetItemNS(namespace: string | null, name: string) {
      // Round-38 #20: LOCAL name VERBATIM — getNamedItemNS(ns,'xlink:src')
      // MISSES a stored local 'src' (the name argument is a localName,
      // never prefix-stripped).
      const key = String(name).toLowerCase();
      const ns = namespace ? String(namespace) : null;
      return (ns !== null ? this.nsAttrNodes.get(`${ns}|${key}`) : this.attrNodes.get(key)) ?? null;
    }
    _namedLength() { return this.attrNodes.size + this.nsAttrNodes.size; }
    _namedItem(index: number) { return [...this.attrNodes.values(), ...this.nsAttrNodes.values()][index] ?? null; }
    // NS-form attribute resets (round-22; namespace fidelity round-23
    // #98): a null/empty namespace is the default namespace and reflects
    // like setAttribute; a FOREIGN namespace stores under its own
    // (ns, local) key and must NOT reflect into src/srcObject (the IDL
    // reflects only the no-namespace attribute). Node NS forms track
    // attachment by identity per (ns, local), like the node forms.
    private nsAttrs = new Map<string, string>();
    private nsAttrNodes = new Map<string, unknown>();
    setAttributeNS(namespace: string | null, name: string, value: string) {
      const key = String(name).toLowerCase().split(':').pop()!;
      const ns = namespace ? String(namespace) : null;
      if (ns !== null) {
        // Foreign-ns string set also updates an attached (ns,local) node
        // in place (identity retained), still without reflecting.
        // Round-35: with NO node attached yet the string set CREATES an
        // attached FakeAttr (real DOM associates one, carrying the
        // namespace) — previously a foreign string-seed read ABSENT to
        // the node probe (getAttributeNodeNS null) while present to
        // getAttributeNS, inverting removeAttributeNodeNS legs.
        const prevNsNode = this.nsAttrNodes.get(`${ns}|${key}`) as { value?: string } | undefined;
        if (prevNsNode) nativeAttrValueSet(prevNsNode, value);
        else {
          const seededNode = new FakeAttr(String(name), String(value), ns);
          seededNode.ownerElement = this;
          this.nsAttrNodes.set(`${ns}|${key}`, seededNode);
        }
        this.nsAttrs.set(`${ns}|${key}`, String(value));
        return;
      }
      // Null-ns setAttributeNS is setAttribute: update the node in place,
      // CREATING an attached FakeAttr when none exists yet (the
      // setAttribute twin — round-35; a first null-ns string set reads
      // present to the node probe, like a first setAttribute).
      const prevNode = this.attrNodes.get(key) as { value?: string } | undefined;
      if (prevNode) nativeAttrValueSet(prevNode, value);
      else { const seededNode = new FakeAttr(key, String(value)); seededNode.ownerElement = this; this.attrNodes.set(key, seededNode); }
      this.attrs.set(key, String(value));
      if (key === 'src') this.srcLevel = String(value);
    }
    removeAttributeNS(namespace: string | null, name: string) {
      // Round-38 #20: LOCAL name VERBATIM — removeAttributeNS(ns,
      // 'xlink:src') removes NOTHING (a miss, src intact), never a
      // prefix-stripped hit on the stored local 'src'.
      const key = String(name).toLowerCase();
      const ns = namespace ? String(namespace) : null;
      if (ns !== null) {
        // Round-35: a foreign string removal DETACHES the attached
        // (ns,local) node too (ownerElement → null, node probe agrees
        // with the value store) — previously the node lingered attached
        // after its value was removed.
        const prevNsNode = this.nsAttrNodes.get(`${ns}|${key}`);
        if (prevNsNode) { try { (prevNsNode as { ownerElement?: unknown }).ownerElement = null; } catch {} this.nsAttrNodes.delete(`${ns}|${key}`); }
        this.nsAttrs.delete(`${ns}|${key}`);
        return;
      }
      const prevNode = this.attrNodes.get(key);
      if (prevNode) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} this.attrNodes.delete(key); }
      this.attrs.delete(key);
      if (key === 'src') this.srcLevel = '';
    }
    setAttributeNodeNS(namespace: string | null, attr: { name: string; value: string; ownerElement?: unknown; namespace?: string | null }) {
      const ns = namespace ? String(namespace) : null;
      const attrNs = attr.namespace ? String(attr.namespace) : null;
      if (attrNs !== ns) throw new Error(`Failed to execute 'setAttributeNodeNS' on 'Element': attribute namespace mismatch`);
      if (ns !== null) {
        const key = String(attr.name).toLowerCase().split(':').pop()!;
        // Round-35: the foreign-ns branch checks in-use like the null-ns
        // branch below — reusing an Attr owned by another element throws
        // ('already in use') instead of silently re-attaching it.
        if (attr.ownerElement != null && attr.ownerElement !== this) {
          throw new Error(`Failed to execute 'setAttributeNodeNS' on 'Element': attribute '${key}' is already in use`);
        }
        const nsKey = `${ns}|${key}`;
        const prevNode = this.nsAttrNodes.get(nsKey);
        if (prevNode && prevNode !== attr) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} }
        this.nsAttrNodes.set(nsKey, attr);
        try { attr.ownerElement = this; } catch {}
        this.nsAttrs.set(nsKey, String(attr.value));
        return prevNode ?? null;
      }
      // Null-ns is implemented NATIVELY here (own storage, round-25) — NOT by
      // delegating to this.setAttributeNode, which the preload WRAPS: that
      // delegation let the non-NS wrap clear the deferred play and masked a
      // deleted setAttributeNodeNS wrap. Only the NS wrap may clear now.
      const key = String(attr.name).toLowerCase().split(':').pop()!;
      if (attr.ownerElement != null && attr.ownerElement !== this) {
        throw new Error(`Failed to execute 'setAttributeNodeNS' on 'Element': attribute '${key}' is already in use`);
      }
      const prevNode = this.attrNodes.get(key);
      if (prevNode && prevNode !== attr) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} }
      this.attrNodes.set(key, attr);
      try { attr.ownerElement = this; } catch {}
      this.attrs.set(key, String(attr.value));
      if (key === 'src') this.srcLevel = String(attr.value);
      return prevNode ?? null;
    }
    removeAttributeNodeNS(namespace: string | null, localName: string) {
      // Round-37 #21: LOCAL name VERBATIM — removing 'xlink:src' misses
      // the stored local 'src' and THROWS (not associated), never a
      // prefix-stripped hit on 'src'.
      const key = String(localName).toLowerCase();
      const ns = namespace ? String(namespace) : null;
      if (ns !== null) {
        const nsKey = `${ns}|${key}`;
        const node = this.nsAttrNodes.get(nsKey);
        if (!node) throw new Error(`Failed to execute 'removeAttributeNodeNS' on 'Element': attribute '${key}' is not associated with this element`);
        this.nsAttrNodes.delete(nsKey);
        try { (node as { ownerElement?: unknown }).ownerElement = null; } catch {}
        this.nsAttrs.delete(nsKey);
        return node;
      }
      // Null-ns implemented natively (round-25) for the same reason as the
      // setter above: never route through the WRAPPED removeAttributeNode.
      const node = this.attrNodes.get(key) as { name: string; value?: string; ownerElement?: unknown } | undefined;
      if (!node || (node.ownerElement != null && node.ownerElement !== this)) {
        throw new Error(`Failed to execute 'removeAttributeNodeNS' on 'Element': attribute '${key}' is not associated with this element`);
      }
      this.attrNodes.delete(key);
      try { node.ownerElement = null; } catch {}
      this.attrs.delete(key);
      if (key === 'src') this.srcLevel = '';
      return node;
    }
    load() {
      this.paused = true;
      // The native load empties ASYNCHRONOUSLY: queue the event so a test
      // can prove the preload's load() WRAPPER discarded the deferred play
      // synchronously, before any emptied listener could have run.
      queueMicrotask(() => { this.dispatchEvent(new Event('emptied')); });
    }
    outputLevel() { return this.level; }
    // Realistic pause() (round-28 #5): native pause flips `paused` AND
    // fires a `pause` event — synchronously, like the real platform (on
    // an actual playing→paused transition). Without the event the
    // preload's pause-event listener never ran in this harness, so a
    // mutant clearing deferred intent from that listener passed every
    // host-pause/thaw leg. The host's own pauseMedia records intent
    // BEFORE calling this native pause, so the event it fires must not
    // clear that intent (pinned by the round-28 #5 leg below).
    pause() {
      const wasPaused = this.paused;
      this.paused = true;
      if (!wasPaused) this.dispatchEvent(new Event('pause'));
    }
    // Set by the rejected-play() pin: the native play rejects (autoplay
    // policy style) and leaves the element paused.
    failPlay = false;
    // Round-31 #27: synchronous-throw option — a real native play() THROWS
    // synchronously (not just rejects) for e.g. a removed element / invalid
    // state. An `async` fake method can never reproduce that (its throw
    // becomes a rejection the preload's `?.catch` then handles), so the
    // thaw-loop try/catch leg needs this non-async throw path. The normal
    // and failPlay paths still return promises like the real API.
    failPlaySync = false;
    play(): Promise<void> {
      // Round-47 #93: record currentTime at native-play entry (guarded:
      // a throwing currentTime getter rig must not break the fake play).
      try { this.playCurrentTimes.push(this.currentTime); } catch { this.playCurrentTimes.push(Number.NaN); }
      if (this.failPlaySync) { this.paused = true; throw new Error('NotAllowedError: play() threw synchronously'); }
      if (this.failPlay) { this.paused = true; return Promise.reject(new Error('NotAllowedError: play() was rejected')); }
      this.paused = false;
      return Promise.resolve();
    }
  }
  // Round-43 #93: volume-descriptor rigs — a non-configurable prototype
  // volume accessor (trap install must skip; syncMedia still drives the
  // captured native accessors). The throwing-descriptor rig is built at
  // the sandbox boundary below (Proxy prototype).
  if (opts.volumeNonConfigurable) {
    const desc = Object.getOwnPropertyDescriptor(Media.prototype, 'volume')!;
    Object.defineProperty(Media.prototype, 'volume', { ...desc, configurable: false });
  }
  class AudioNode {
    static nativeConnect = vi.fn();
    static nativeDisconnect = vi.fn();
    // Receiver identity of every native call, in order: the preload routes
    // destination connects through a master gain, and only the
    // master→destination hookup may receive on the master — every
    // page-initiated call must keep the originating node as `this`.
    static connectReceivers: unknown[] = [];
    static disconnectReceivers: unknown[] = [];
    constructor(readonly context: object, readonly mediaElement?: Media) {}
    // Rest-args forwarding (like the native WebIDL overloads): extra port
    // arguments must reach the native stubs verbatim, and a no-arg
    // disconnect() must arrive with NO arguments (disconnect-all semantics).
    connect(destination: unknown, ...ports: unknown[]) { AudioNode.connectReceivers.push(this); AudioNode.nativeConnect(destination, ...ports); return destination; }
    disconnect(...args: unknown[]) { AudioNode.disconnectReceivers.push(this); AudioNode.nativeDisconnect(...args); }
  }
  const playing = new Media();
  const idle = new Media();
  idle.tagName = 'AUDIO';
  const animation = {
    id: 'scene-anim',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  const reveal = {
    id: 'truongpaper-reveal',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  const animations = [animation, reveal];
  // Realistic native timers: unique handles tracked in a map, clear* removes
  // them, and tests fire the captured native callbacks explicitly — the
  // preload's timer freeze/clear/re-arm logic only means something against
  // handles that behave like the real platform's.
  const timerHandles = new Map<number, { cb: unknown; delay?: number; args: unknown[] }>();
  let nextTimerHandle = 100;
  const armTimer = (cb: unknown, delay: number | undefined, args: unknown[]) => {
    const handle = ++nextTimerHandle;
    timerHandles.set(handle, { cb, delay, args });
    return handle;
  };
  const timeout = vi.fn((handler: unknown, delay?: number, ...args: unknown[]) => armTimer(handler, delay, args));
  const interval = vi.fn((handler: unknown, delay?: number, ...args: unknown[]) => armTimer(handler, delay, args));
  const clearTimeoutNative = vi.fn((handle: number) => { timerHandles.delete(handle); });
  const clearIntervalNative = vi.fn((handle: number) => { timerHandles.delete(handle); });
  // Sandbox Element/AudioContext so creation-while-paused paths are exercised.
  class FakeAnimation {
    // Round-50 #93 throwing-playState MODE: a real prototype accessor
    // pair (backing level) so a test can poison reads from birth
    // (constructor/animate options) or mid-flight
    // (setThrowingPlayStateForTest) while writes still land — the
    // preload's guarded reads must treat unknown as 'running' without
    // any getter escape. Heal returns the backing level readably.
    private playStateLevel = 'running';
    private playStateThrowing = false;
    pauseCalls = 0;
    playCalls = 0;
    reverseCalls = 0;
    get playState() {
      if (this.playStateThrowing) throw new Error('FakeAnimation playState getter exploded50');
      return this.playStateLevel;
    }
    set playState(value: string) { this.playStateLevel = value; }
    setThrowingPlayStateForTest(throwing: boolean) { this.playStateThrowing = throwing; }
    healPlayStateForTest(): string {
      this.playStateThrowing = false;
      return this.playStateLevel;
    }
    // Real prototype playbackRate accessor: the preload's rate-setter trap
    // looks up the descriptor on Animation.prototype (walking the chain)
    // and only installs when a configurable setter exists — a plain field
    // would leave the trap uninstalled and script assignments while
    // paused would never re-sync in this harness.
    private rateLevel = 1;
    get playbackRate() { return this.rateLevel; }
    set playbackRate(value: number) { this.rateLevel = value; }
    // Real prototype accessors for timeline/startTime: the preload's
    // timing traps look up the descriptor (walking the prototype chain)
    // and wrap the SETTER — a plain field would leave desc.set undefined
    // and the trap would never install. The native setters simulate the
    // real restart-on-assignment (a fresh startTime/timeline on a
    // paused/idle animation starts it playing), which is exactly what
    // the trap must re-pause + rate-sync while host-paused.
    private timelineLevel: unknown = null;
    get timeline() { return this.timelineLevel; }
    set timeline(value: unknown) { this.timelineLevel = value; this.playState = 'running'; }
    private startTimeLevel: number | null = null;
    get startTime() { return this.startTimeLevel; }
    set startTime(value: number | null) { this.startTimeLevel = value; this.playState = 'running'; }
    // Real prototype currentTime accessor (round-20 #98): the preload's
    // timing-trap loop covers currentTime alongside timeline/startTime,
    // but a plain field would leave desc.set undefined and the trap would
    // never install — a page seek assignment while paused would then
    // restart the animation uncaught. The native setter simulates the
    // real seek-restart (paused/idle animation starts playing).
    private currentTimeLevel: number | null = null;
    get currentTime() { return this.currentTimeLevel; }
    set currentTime(value: number | null) { this.currentTimeLevel = value; this.playState = 'running'; }
    // Real WAAPI constructor form: new Animation(keyframes, timeline,
    // { id }) — the id arrives in the THIRD argument's options, never as
    // the first argument. Every argument is recorded verbatim so a test
    // can prove the preload wrapper forwards keyframes/timeline/options
    // unchanged (multi-arg forwarding).
    readonly keyframes: unknown;
    readonly timelineArg: unknown;
    readonly id: string;
    readonly receivedArgs: unknown[];
    constructor(...args: unknown[]) {
      this.receivedArgs = args;
      this.keyframes = args[0];
      this.timelineArg = args[1];
      this.id = (args[2] as { id?: string } | undefined)?.id ?? '';
      // Throwing-playState mode from birth (round-50 #93): poisoned
      // BEFORE the preload's creation wraps read playState, so the
      // ctor/animate wrap legs exercise guarded reads at creation.
      if ((args[2] as { throwingPlayState?: unknown } | undefined)?.throwingPlayState === true) {
        this.playStateThrowing = true;
      }
      // Timeline lands on the INTERNAL SLOT (timelineLevel), bypassing the
      // prototype `timeline` setter (round-25): assigning through the JS
      // setter fired the preload's prototype seek trap DURING construction,
      // which host-paused the animation before the constructor/animate wraps
      // ever ran — deleting those wraps still passed. The native constructor
      // sets its internal timeline slot without invoking the JS setter, and
      // the fake must too, so the wraps are the only pausers at creation.
      if (args.length > 1) this.timelineLevel = args[1];
    }
    pause() { this.pauseCalls += 1; this.playState = 'paused'; }
    play() { this.playCalls += 1; this.playState = 'running'; }
    // The preload wraps Animation.prototype.play AND .reverse: both are
    // direct WAAPI starts that must re-pause/rate-sync while paused.
    // Native reverse() negates the playback rate (a zero rate lands at
    // -1); the preload's wrap is sign-aware about exactly this, so the
    // fake must apply the same negation or the sign pin below is vacuous.
    // The negation writes rateLevel DIRECTLY (the native internal slot),
    // never through the JS playbackRate setter: routing it through the
    // setter would let the preload's rate-setter TRAP do the re-sync and
    // the reverse-wrap sign-sync leg would pass with the wrap deleted.
    reverse() {
      this.reverseCalls += 1;
      this.rateLevel = this.rateLevel === 0 ? -1 : -this.rateLevel;
      this.playState = 'running';
    }
    // Native WAAPI updatePlaybackRate(rate): sets the rate directly on
    // the internal slot, bypassing the JS playbackRate setter — exactly
    // why the preload needs its own wrap for it (the setter trap never
    // fires). A permissive fake routing this through the setter would
    // let the trap pass the leg with the updatePlaybackRate wrap deleted.
    updatePlaybackRate(value?: number) {
      if (value !== undefined) this.rateLevel = value;
    }
  }
  // Fake shadow root with capturable listeners, so a test can dispatch a
  // `play` event through the handler the preload wires into the root.
  // Fake SVGSVGElement for SMIL: duck-typed pauseAnimations/unpause/
  // get/setCurrentTime + animationsPaused, with call recording. The
  // preload collects these via document.querySelectorAll('svg') (and
  // shadow roots'), so the harness document must return them for 'svg'.
  // Fake SVGSVGElement CONSTRUCTOR (round-20 #98): the preload wraps
  // SVGSVGElement.prototype.{pause,unpause}Animations/setCurrentTime when
  // the constructor is in scope — without exposing it in the sandbox the
  // wraps never installed in this harness and page-call legs (a page
  // unpauseAnimations() while host-paused) were unreachable. The SMIL
  // methods live on THIS prototype (like the real platform), so the
  // preload's wraps land here; FakeSvg instances inherit them.
  class FakeSVGSVGElement {
    pauseCalls = 0;
    unpauseCalls = 0;
    setTimeCalls: number[] = [];
    protected timeLevel = 0;
    protected pausedLevel = false;
    pauseAnimations() { this.pauseCalls += 1; this.pausedLevel = true; }
    unpauseAnimations() { this.unpauseCalls += 1; this.pausedLevel = false; }
    animationsPaused() { return this.pausedLevel; }
    getCurrentTime() { return this.timeLevel; }
    setCurrentTime(value: number) { this.setTimeCalls.push(value); this.timeLevel = value; }
  }
  class FakeSvg extends FakeSVGSVGElement {
    tagName = 'svg';
    localName = 'svg';
    children: unknown[] = [];
    constructor(initialTime = 0, initiallyPaused = false) {
      super();
      this.timeLevel = initialTime;
      this.pausedLevel = initiallyPaused;
    }
  }
  class FakeShadowRoot {
    // Real ShadowRoot.host back-reference: the preload's
    // pruneDisconnectedShadowRoots resolves root.host (or its recorded
    // host map) and prunes when host.isConnected === false. Without a
    // host backref that prune could never execute in this harness.
    host: unknown = null;
    constructor(host: unknown = null) { this.host = host; }
    handlers = new Map<string, Array<{ handler: (event: { target: unknown; composedPath?: () => unknown[] }) => void; capture: boolean }>>();
    // Elements living directly in this tree (nested-host fixtures): the
    // preload's recursive scan reaches them via querySelectorAll('*').
    elements: unknown[] = [];
    // Shadow-tree animations (document.getAnimations excludes them; the
    // preload's collectAnimations walk reaches them through this method).
    animations: Array<{ id?: string; playState: string; playbackRate: number; pause(): void; play(): void }> = [];
    getAnimations() { return this.animations; }
    // Selector-aware: propagatePausedToSubframes asks shadow roots for
    // 'iframe' specifically — returning every element would also "work"
    // for frame fakes but could not prove the selector is honored (a
    // non-frame element with a contentWindow-shaped prop must not be
    // treated as a frame from the '*' list).
    querySelectorAll(selector?: string) {
      // Real descendant search (round-27 #13): a real ShadowRoot query
      // walks the whole shadow tree, so an <svg>/<iframe> nested inside a
      // <div> in the root must be found — the old direct-children filter
      // only saw elements pushed straight into `elements`, hiding exactly
      // the nested cases the SMIL/subframe sweeps must reach.
      const descendants: unknown[] = [];
      {
        const seen = new Set<unknown>();
        const walk = (node: unknown): void => {
          if (!node || (typeof node !== 'object' && typeof node !== 'function') || seen.has(node)) return;
          seen.add(node);
          descendants.push(node);
          try {
            const kids = (node as { children?: unknown }).children;
            if (Array.isArray(kids)) for (const kid of kids) walk(kid);
          } catch {}
        };
        for (const el of this.elements) walk(el);
      }
      if (typeof selector === 'string' && selector.includes('iframe')) {
        return descendants.filter((el) => (el as { tagName?: unknown }).tagName === 'IFRAME');
      }
      if (typeof selector === 'string' && selector.includes('source')) {
        return descendants.filter((el) => (el as { tagName?: unknown }).tagName === 'SOURCE' || (el as { localName?: unknown }).localName === 'source');
      }
      if (typeof selector === 'string' && selector.includes('svg')) {
        return descendants.filter((el) => el instanceof FakeSvg);
      }
      if (typeof selector === 'string' && (selector.includes('video') || selector.includes('audio'))) {
        const wantVideo = selector.includes('video');
        const wantAudio = selector.includes('audio');
        return descendants.filter((el) => el instanceof Media && ((wantVideo && el.tagName === 'VIDEO') || (wantAudio && el.tagName === 'AUDIO')));
      }
      return descendants;
    }
    // The preload's scan walks child lists directly now (children ??
    // childNodes), so a shadow root's elements must surface as children.
    get children() { return this.elements; }
    addEventListener(type: string, handler: (event: { target: unknown; composedPath?: () => unknown[] }) => void, options?: boolean | { capture?: boolean }) {
      const capture = options === true || (typeof options === 'object' && options !== null && options.capture === true);
      this.handlers.set(type, [...(this.handlers.get(type) ?? []), { handler, capture }]);
    }
    // Real removeEventListener semantics, CAPTURE FLAG INCLUDED: the
    // preload wires with `true` and its prune path removes with `true` —
    // a removal with the wrong capture flag must fail silently (the
    // listener stays), exactly like a real EventTarget. Without the flag
    // the fake accepted any removal, hiding a wrong-flag prune.
    removeEventListener(type: string, handler: (event: { target: unknown; composedPath?: () => unknown[] }) => void, options?: boolean | { capture?: boolean }) {
      const capture = options === true || (typeof options === 'object' && options !== null && options.capture === true);
      this.handlers.set(type, (this.handlers.get(type) ?? []).filter((h) => !(h.handler === handler && h.capture === capture)));
    }
    dispatch(type: string, event: { target: unknown; composedPath?: () => unknown[] }) {
      for (const entry of this.handlers.get(type) ?? []) entry.handler(event);
    }
  }
  class FakeElement {
    shadowRoot: FakeShadowRoot | null = null;
    // Real Element.isConnected: tests flip this to simulate removal from
    // the document (the preload prune checks host.isConnected === false).
    isConnected = true;
    style = {} as Record<string, string>;
    children: unknown[] = [];
    querySelectorAll(selector?: string) {
      if (typeof selector === 'string' && selector.includes('source')) {
        return this.children.filter((el) => (el as { tagName?: unknown }).tagName === 'SOURCE' || (el as { localName?: unknown }).localName === 'source');
      }
      if (typeof selector === 'string' && selector.includes('iframe')) {
        return this.children.filter((el) => (el as { tagName?: unknown }).tagName === 'IFRAME');
      }
      if (typeof selector === 'string' && selector.includes('svg')) {
        return this.children.filter((el) => el instanceof FakeSvg);
      }
      if (typeof selector === 'string' && (selector.includes('video') || selector.includes('audio'))) {
        const wantVideo = selector.includes('video');
        const wantAudio = selector.includes('audio');
        return this.children.filter((el) => el instanceof Media && ((wantVideo && el.tagName === 'VIDEO') || (wantAudio && el.tagName === 'AUDIO')));
      }
      return this.children;
    }
    animate(keyframes?: unknown, options?: { id?: string; throwingPlayState?: boolean }) { return new FakeAnimation(keyframes, undefined, options); }
    attachShadow(init?: { mode?: string }) {
      const root = new FakeShadowRoot(this);
      // Real semantics: a CLOSED root is returned to the caller but is
      // NOT exposed as host.shadowRoot (open roots are).
      this.shadowRoot = init?.mode === 'closed' ? null : root;
      return root;
    }
  }
  // Fake Attr: the preload wraps Attr.prototype's `value` setter (a real
  // prototype accessor here) so an attached src/srcobject attr's value
  // write clears the owner media element's deferred play while paused.
  class FakeAttr {
    ownerElement: unknown = null;
    private valueLevel: string;
    // Round-35: an Attr CARRIES its namespace (null = no-namespace), like
    // the real platform — foreign-ns seeded/attached nodes must read
    // their namespace back, and the value-write reflection below keys
    // off it (foreign writes land in the owner's (ns,local) store, never
    // the reflected IDL attribute).
    constructor(readonly name: string, value = '', readonly namespace: string | null = null) { this.valueLevel = String(value); }
    // Round-51 #93: real Attr surface — namespaceURI mirrors the carried
    // namespace, localName is the name after any prefix (the preload's
    // removeAttributeNode presence probe reads exactly these two).
    get namespaceURI() { return this.namespace; }
    get localName() { return String(this.name).split(':').pop()!; }
    get prefix() {
      const idx = String(this.name).indexOf(':');
      return idx > 0 ? String(this.name).slice(0, idx) : null;
    }
    // Native-slot write bypassing the JS `value` setter (and therefore the
    // preload's wrapped Attr.prototype trap): used by the fakes' native
    // string-form setAttribute paths — see nativeAttrValueSet above.
    _setValueNative(value: string) { this.valueLevel = String(value); }
    get value() { return this.valueLevel; }
    set value(value: string) {
      this.valueLevel = String(value);
      // Live reflection (round-24 #98): writing an ATTACHED Attr's value
      // updates the owner's attribute map + reflected IDL level directly
      // (internal slots, NOT the wrapped IDL setter — routing through
      // `owner.src =` would let the preload's src trap do the clear and
      // mask a deleted Attr.prototype trap). Detached (ownerless)
      // writes reflect nowhere, like the real DOM.
      const owner = this.ownerElement as { attrs?: Map<string, string>; nsAttrs?: Map<string, string>; srcLevel?: string } | null;
      if (owner && typeof owner === 'object') {
        const key = String(this.name).toLowerCase().split(':').pop()!;
        // Round-35 namespace-aware reflection: a FOREIGN-ns Attr's value
        // write updates only the owner's (ns, local) store — it must NOT
        // reflect into the no-namespace attribute map or the src IDL
        // level (the preload's value trap above is ns-blind and still
        // discards deferred play on the local name; the FAKE's storage
        // is not).
        const ns = this.namespace ? String(this.namespace) : null;
        if (ns !== null) {
          try { owner.nsAttrs?.set?.(`${ns}|${key}`, String(value)); } catch {}
          return;
        }
        try { owner.attrs?.set?.(key, String(value)); } catch {}
        if (key === 'src' && 'srcLevel' in owner) {
          try { owner.srcLevel = String(value); } catch {}
        }
      }
    }
  }
  // Fake HTMLSourceElement: prototype `src` accessor (wrapped by the
  // preload) plus setAttribute/removeAttribute (also wrapped) — a source
  // child's src swap / observer add-remove resets its parent media.
  class FakeSourceElement {
    parentNode: unknown = null;
    tagName = 'SOURCE';
    localName = 'source';
    nodeName = 'SOURCE';
    private srcLevel = '';
    private attrs = new Map<string, string>();
    get src() { return this.srcLevel; }
    set src(value: string) { this.srcLevel = String(value); }
    setAttribute(name: string, value: string) {
      const key = String(name).toLowerCase();
      // String-form set UPDATES any attached Attr node IN PLACE (real
      // DOM — round-24 #98 fake-fidelity fix, mirroring the media fake):
      // the same node stays associated with its new value, so a later
      // removeAttributeNode(old) succeeds. Round-34: with no node
      // attached yet the string set CREATES one (media twin), so a
      // string-seeded <source> src reads present to the node probe.
      const prevNode = this.attrNodes.get(key) as { value?: string } | undefined;
      if (prevNode) nativeAttrValueSet(prevNode, value);
      else { const seededNode = new FakeAttr(key, String(value)); seededNode.ownerElement = this; this.attrNodes.set(key, seededNode); }
      this.attrs.set(key, String(value));
      if (key === 'src') this.srcLevel = String(value);
    }
    getAttribute(name: string) {
      const key = String(name).toLowerCase();
      return this.attrs.has(key) ? this.attrs.get(key)! : null;
    }
    // Presence probes (round-31 #22): the preload's attributePresence
    // prefers hasAttribute/hasAttributeNS, then getAttributeNS — without
    // these on the fakes the NS branch fell back to "assumed present" for
    // foreign namespaces and absence legs could never execute. NS arg
    // order is (namespace, name): swapping them must miss, pinned below.
    hasAttribute(name: string) {
      return this.attrs.has(String(name).toLowerCase());
    }
    hasAttributeNS(namespace: string | null, name: string) {
      // Round-36 #20: NS getters take the LOCAL name VERBATIM — real DOM
      // get/hasAttributeNS(ns, 'xlink:href') looks up localName
      // 'xlink:href' and MISSES an attribute stored as local 'href' in
      // that namespace. Stripping the prefix here made prefixed probes
      // falsely hit (inverting presence-based discard legs).
      const key = String(name).toLowerCase();
      const ns = namespace ? String(namespace) : null;
      return ns !== null ? this.nsAttrs.has(`${ns}|${key}`) : this.attrs.has(key);
    }
    getAttributeNS(namespace: string | null, name: string) {
      const key = String(name).toLowerCase();
      const ns = namespace ? String(namespace) : null;
      if (ns !== null) return this.nsAttrs.has(`${ns}|${key}`) ? this.nsAttrs.get(`${ns}|${key}`)! : null;
      return this.attrs.has(key) ? this.attrs.get(key)! : null;
    }
    // Node-form presence probe (round-33): the preload's
    // `attributeNodeRemovalChanges` prefers getAttributeNodeNS
    // (namespace, name) != null where the engine exposes it — without
    // this on the fakes the probe fell back to the hasAttributeNS
    // chain and the NodeNS absent-remove legs could not pin the
    // node-probe path (or its arg order).
    getAttributeNodeNS(namespace: string | null, name: string) {
      // Round-37 #21: LOCAL name VERBATIM (no prefix strip) — a prefixed
      // probe ('xlink:src') MISSES an attribute stored as local 'src',
      // exactly like get/hasAttributeNS (round-36 #20). Stripping here
      // made prefixed node probes falsely hit.
      const key = String(name).toLowerCase();
      const ns = namespace ? String(namespace) : null;
      if (ns !== null) return this.nsAttrNodes.get(`${ns}|${key}`) ?? null;
      return this.attrNodes.get(key) ?? null;
    }
    removeAttribute(name: string) {
      const key = String(name).toLowerCase();
      const prevNode = this.attrNodes.get(key);
      if (prevNode) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} this.attrNodes.delete(key); }
      this.attrs.delete(key);
      if (key === 'src') this.srcLevel = '';
    }
    // Node-form attribute resets on <source> (the preload wraps both on
    // HTMLSourceElement.prototype): same identity attachment tracking as
    // the media fake — reused/foreign Attrs throw, detached removals throw.
    private attrNodes = new Map<string, unknown>();
    setAttributeNode(attr: { name: string; value: string; ownerElement?: unknown }) {
      const key = String(attr.name).toLowerCase();
      if (attr.ownerElement != null && attr.ownerElement !== this) {
        throw new Error(`Failed to execute 'setAttributeNode' on 'Element': attribute '${key}' is already in use`);
      }
      // Real DOM returns the replaced Attr node itself (identity) or null.
      const prevNode = this.attrNodes.get(key);
      if (prevNode && prevNode !== attr) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} }
      this.attrNodes.set(key, attr);
      try { attr.ownerElement = this; } catch {}
      this.attrs.set(key, String(attr.value));
      if (key === 'src') this.srcLevel = String(attr.value);
      return prevNode ?? null;
    }
    removeAttributeNode(attr: { name: string; value?: string; ownerElement?: unknown }) {
      const key = String(attr.name).toLowerCase();
      if ((attr.ownerElement != null && attr.ownerElement !== this) || this.attrNodes.get(key) !== attr) {
        // Round-51 #93: foreign-namespace identity fallback (Media twin).
        for (const [nsKey, nsNode] of this.nsAttrNodes) {
          if (nsNode === attr) {
            this.nsAttrNodes.delete(nsKey);
            try { attr.ownerElement = null; } catch {}
            this.nsAttrs.delete(nsKey);
            return attr;
          }
        }
        throw new Error(`Failed to execute 'removeAttributeNode' on 'Element': attribute '${key}' is not associated with this element`);
      }
      this.attrNodes.delete(key);
      try { attr.ownerElement = null; } catch {}
      this.attrs.delete(key);
      if (key === 'src') this.srcLevel = '';
      return attr;
    }
    // toggleAttribute + attributes NamedNodeMap on <source> (round-25, Media
    // twin): the preload wraps sourceProto.toggleAttribute, so it must exist
    // here for that wrap to install/execute.
    private attrMapInstance: FakeNamedNodeMap | null = null;
    get attributes() {
      if (!this.attrMapInstance) this.attrMapInstance = new FakeNamedNodeMap(this);
      return this.attrMapInstance;
    }
    toggleAttribute(name: string, force?: boolean) {
      const key = String(name).toLowerCase();
      const present = this.attrs.has(key);
      const want = force === undefined ? !present : Boolean(force);
      if (want && !present) {
        { const seededNode = new FakeAttr(key, ''); seededNode.ownerElement = this; this.attrNodes.set(key, seededNode); }
        this.attrs.set(key, '');
        if (key === 'src') this.srcLevel = '';
      } else if (!want && present) {
        const prevNode = this.attrNodes.get(key);
        if (prevNode) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} this.attrNodes.delete(key); }
        this.attrs.delete(key);
        if (key === 'src') this.srcLevel = '';
      }
      return want;
    }
    _namedSetItem(attr: FakeAttrLike) {
      const key = String(attr.name).toLowerCase().split(':').pop()!;
      if (attr.ownerElement != null && attr.ownerElement !== this) {
        throw new Error(`Failed to execute 'setNamedItem' on 'Element': attribute '${key}' is already in use`);
      }
      const prevNode = this.attrNodes.get(key);
      if (prevNode && prevNode !== attr) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} }
      this.attrNodes.set(key, attr);
      try { attr.ownerElement = this; } catch {}
      this.attrs.set(key, String(attr.value));
      if (key === 'src') this.srcLevel = String(attr.value);
      return prevNode ?? null;
    }
    _namedRemoveItem(name: string) {
      const key = String(name).toLowerCase().split(':').pop()!;
      const node = this.attrNodes.get(key) as FakeAttrLike | undefined;
      if (!node) throw new Error(`Failed to execute 'removeNamedItem' on 'Element': attribute '${key}' is not found`);
      this.attrNodes.delete(key);
      try { node.ownerElement = null; } catch {}
      this.attrs.delete(key);
      if (key === 'src') this.srcLevel = '';
      return node;
    }
    _namedSetItemNS(namespace: string | null, attr: FakeAttrLike) {
      const ns = namespace ? String(namespace) : null;
      const attrNs = attr.namespace ? String(attr.namespace) : null;
      if (attrNs !== ns) throw new Error(`Failed to execute 'setNamedItemNS' on 'Element': attribute namespace mismatch`);
      if (ns !== null) {
        const key = String(attr.name).toLowerCase().split(':').pop()!;
        // Round-35: the foreign-ns branch checks in-use like the
        // null-ns branch (_namedSetItem) — reusing an Attr owned by
        // another element throws instead of silently re-attaching.
        if (attr.ownerElement != null && attr.ownerElement !== this) {
          throw new Error(`Failed to execute 'setNamedItemNS' on 'Element': attribute '${key}' is already in use`);
        }
        const nsKey = `${ns}|${key}`;
        const prevNode = this.nsAttrNodes.get(nsKey);
        if (prevNode && prevNode !== attr) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} }
        this.nsAttrNodes.set(nsKey, attr);
        try { attr.ownerElement = this; } catch {}
        this.nsAttrs.set(nsKey, String(attr.value));
        return prevNode ?? null;
      }
      return this._namedSetItem(attr);
    }
    _namedRemoveItemNS(namespace: string | null, name: string) {
      // Round-37 #21: LOCAL name VERBATIM in BOTH branches — a prefixed
      // removal ('xlink:src') misses the stored local 'src' and throws
      // not-found. The null branch is implemented natively here (own
      // verbatim key) instead of delegating to _namedRemoveItem, whose
      // qualified-name strip would falsely hit.
      const ns = namespace ? String(namespace) : null;
      const key = String(name).toLowerCase();
      if (ns !== null) {
        const nsKey = `${ns}|${key}`;
        const node = this.nsAttrNodes.get(nsKey);
        if (!node) throw new Error(`Failed to execute 'removeNamedItemNS' on 'Element': attribute '${key}' is not found`);
        this.nsAttrNodes.delete(nsKey);
        try { (node as { ownerElement?: unknown }).ownerElement = null; } catch {}
        this.nsAttrs.delete(nsKey);
        return node;
      }
      const node = this.attrNodes.get(key) as FakeAttrLike | undefined;
      if (!node) throw new Error(`Failed to execute 'removeNamedItemNS' on 'Element': attribute '${key}' is not found`);
      this.attrNodes.delete(key);
      try { node.ownerElement = null; } catch {}
      this.attrs.delete(key);
      if (key === 'src') this.srcLevel = '';
      return node;
    }
    _namedGetItem(name: string) {
      return this.attrNodes.get(String(name).toLowerCase().split(':').pop()!) ?? null;
    }
    _namedGetItemNS(namespace: string | null, name: string) {
      // Round-38 #20: LOCAL name VERBATIM — getNamedItemNS(ns,'xlink:src')
      // MISSES a stored local 'src' (the name argument is a localName,
      // never prefix-stripped).
      const key = String(name).toLowerCase();
      const ns = namespace ? String(namespace) : null;
      return (ns !== null ? this.nsAttrNodes.get(`${ns}|${key}`) : this.attrNodes.get(key)) ?? null;
    }
    _namedLength() { return this.attrNodes.size + this.nsAttrNodes.size; }
    _namedItem(index: number) { return [...this.attrNodes.values(), ...this.nsAttrNodes.values()][index] ?? null; }
    // NS-form attribute resets on <source> (round-22; namespace
    // fidelity round-23 #98), mirroring Media: foreign namespaces never
    // reflect into src; node attachment is tracked per (ns, local).
    private nsAttrs = new Map<string, string>();
    private nsAttrNodes = new Map<string, unknown>();
    setAttributeNS(namespace: string | null, name: string, value: string) {
      const key = String(name).toLowerCase().split(':').pop()!;
      const ns = namespace ? String(namespace) : null;
      if (ns !== null) {
        // Foreign-ns string set also updates an attached (ns,local) node
        // in place (identity retained), still without reflecting.
        // Round-35: with NO node attached yet the string set CREATES an
        // attached FakeAttr (real DOM associates one, carrying the
        // namespace) — previously a foreign string-seed read ABSENT to
        // the node probe (getAttributeNodeNS null) while present to
        // getAttributeNS, inverting removeAttributeNodeNS legs.
        const prevNsNode = this.nsAttrNodes.get(`${ns}|${key}`) as { value?: string } | undefined;
        if (prevNsNode) nativeAttrValueSet(prevNsNode, value);
        else {
          const seededNode = new FakeAttr(String(name), String(value), ns);
          seededNode.ownerElement = this;
          this.nsAttrNodes.set(`${ns}|${key}`, seededNode);
        }
        this.nsAttrs.set(`${ns}|${key}`, String(value));
        return;
      }
      // Null-ns setAttributeNS is setAttribute: update the node in place,
      // CREATING an attached FakeAttr when none exists yet (the
      // setAttribute twin — round-35; a first null-ns string set reads
      // present to the node probe, like a first setAttribute).
      const prevNode = this.attrNodes.get(key) as { value?: string } | undefined;
      if (prevNode) nativeAttrValueSet(prevNode, value);
      else { const seededNode = new FakeAttr(key, String(value)); seededNode.ownerElement = this; this.attrNodes.set(key, seededNode); }
      this.attrs.set(key, String(value));
      if (key === 'src') this.srcLevel = String(value);
    }
    removeAttributeNS(namespace: string | null, name: string) {
      // Round-38 #20: LOCAL name VERBATIM — removeAttributeNS(ns,
      // 'xlink:src') removes NOTHING (a miss, src intact), never a
      // prefix-stripped hit on the stored local 'src'.
      const key = String(name).toLowerCase();
      const ns = namespace ? String(namespace) : null;
      if (ns !== null) {
        // Round-35: a foreign string removal DETACHES the attached
        // (ns,local) node too (ownerElement → null, node probe agrees
        // with the value store) — previously the node lingered attached
        // after its value was removed.
        const prevNsNode = this.nsAttrNodes.get(`${ns}|${key}`);
        if (prevNsNode) { try { (prevNsNode as { ownerElement?: unknown }).ownerElement = null; } catch {} this.nsAttrNodes.delete(`${ns}|${key}`); }
        this.nsAttrs.delete(`${ns}|${key}`);
        return;
      }
      const prevNode = this.attrNodes.get(key);
      if (prevNode) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} this.attrNodes.delete(key); }
      this.attrs.delete(key);
      if (key === 'src') this.srcLevel = '';
    }
    setAttributeNodeNS(namespace: string | null, attr: { name: string; value: string; ownerElement?: unknown; namespace?: string | null }) {
      const ns = namespace ? String(namespace) : null;
      const attrNs = attr.namespace ? String(attr.namespace) : null;
      if (attrNs !== ns) throw new Error(`Failed to execute 'setAttributeNodeNS' on 'Element': attribute namespace mismatch`);
      if (ns !== null) {
        const key = String(attr.name).toLowerCase().split(':').pop()!;
        // Round-35: the foreign-ns branch checks in-use like the null-ns
        // branch below — reusing an Attr owned by another element throws
        // ('already in use') instead of silently re-attaching it.
        if (attr.ownerElement != null && attr.ownerElement !== this) {
          throw new Error(`Failed to execute 'setAttributeNodeNS' on 'Element': attribute '${key}' is already in use`);
        }
        const nsKey = `${ns}|${key}`;
        const prevNode = this.nsAttrNodes.get(nsKey);
        if (prevNode && prevNode !== attr) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} }
        this.nsAttrNodes.set(nsKey, attr);
        try { attr.ownerElement = this; } catch {}
        this.nsAttrs.set(nsKey, String(attr.value));
        return prevNode ?? null;
      }
      // Null-ns NATIVELY on own storage (round-25, Media twin): delegating to
      // the WRAPPED setAttributeNode would mask a deleted NodeNS wrap.
      const key = String(attr.name).toLowerCase().split(':').pop()!;
      if (attr.ownerElement != null && attr.ownerElement !== this) {
        throw new Error(`Failed to execute 'setAttributeNodeNS' on 'Element': attribute '${key}' is already in use`);
      }
      const prevNode = this.attrNodes.get(key);
      if (prevNode && prevNode !== attr) { try { (prevNode as { ownerElement?: unknown }).ownerElement = null; } catch {} }
      this.attrNodes.set(key, attr);
      try { attr.ownerElement = this; } catch {}
      this.attrs.set(key, String(attr.value));
      if (key === 'src') this.srcLevel = String(attr.value);
      return prevNode ?? null;
    }
    removeAttributeNodeNS(namespace: string | null, localName: string) {
      // Round-37 #21: LOCAL name VERBATIM — removing 'xlink:src' misses
      // the stored local 'src' and THROWS (not associated), never a
      // prefix-stripped hit on 'src'.
      const key = String(localName).toLowerCase();
      const ns = namespace ? String(namespace) : null;
      if (ns !== null) {
        const nsKey = `${ns}|${key}`;
        const node = this.nsAttrNodes.get(nsKey);
        if (!node) throw new Error(`Failed to execute 'removeAttributeNodeNS' on 'Element': attribute '${key}' is not associated with this element`);
        this.nsAttrNodes.delete(nsKey);
        try { (node as { ownerElement?: unknown }).ownerElement = null; } catch {}
        this.nsAttrs.delete(nsKey);
        return node;
      }
      // Null-ns natively (round-25): never the WRAPPED removeAttributeNode.
      const node = this.attrNodes.get(key) as { name: string; value?: string; ownerElement?: unknown } | undefined;
      if (!node || (node.ownerElement != null && node.ownerElement !== this)) {
        throw new Error(`Failed to execute 'removeAttributeNodeNS' on 'Element': attribute '${key}' is not associated with this element`);
      }
      this.attrNodes.delete(key);
      try { node.ownerElement = null; } catch {}
      this.attrs.delete(key);
      if (key === 'src') this.srcLevel = '';
      return node;
    }
  }
  // Captured MutationObserver instances: the preload constructs one to scan
  // for pre-existing shadow roots; tests fire its callback explicitly.
  const mutationObservers: Array<{ cb: (records: unknown) => void; observe: ReturnType<typeof vi.fn>; disconnect: ReturnType<typeof vi.fn>; takeRecords: ReturnType<typeof vi.fn>; unobserve: ReturnType<typeof vi.fn>; queuedRecords: unknown[] }> = [];
  // Round-43 #93: mutable observer-fault switches for the install-latch
  // legs — the preload's guarded ctor/observe must fail the attempt
  // retryably (latch stays clear), never unwind the IIFE.
  const observerFaults = { ctorThrowsRemaining: opts.observerCtorThrows ?? 0, observeThrowsRemaining: opts.observerObserveThrows ?? 0 };
  class FakeMutationObserver {
    observe = vi.fn(() => {
      if (observerFaults.observeThrowsRemaining > 0) {
        observerFaults.observeThrowsRemaining -= 1;
        throw new Error('observer observe exploded (round-43)');
      }
    });
    disconnect = vi.fn();
    unobserve = vi.fn();
    // Records queued for the next takeRecords() drain (the preload drains
    // through its scan on prune instead of discarding): a test enqueues a
    // record here, then triggers a prune and watches the scan wire its nodes.
    queuedRecords: unknown[] = [];
    takeRecords = vi.fn(() => this.queuedRecords.splice(0));
    constructor(cb: (records: unknown) => void) {
      if (observerFaults.ctorThrowsRemaining > 0) {
        observerFaults.ctorThrowsRemaining -= 1;
        throw new Error('MutationObserver constructor exploded (round-43)');
      }
      mutationObservers.push({ cb, observe: this.observe, disconnect: this.disconnect, takeRecords: this.takeRecords, unobserve: this.unobserve, queuedRecords: this.queuedRecords });
    }
  }
  class FakeAudioContext {
    // Every constructor argument, verbatim (object identity preserved), so a
    // test can prove the preload wrapper forwards options unchanged.
    receivedArgs: unknown[] = [];
    constructor(...args: unknown[]) { this.receivedArgs = args; }
    state = opts.audioContextState ?? 'running';
    destination = {};
    // suspend lives on the PROTOTYPE (counted natively here): the preload
    // wraps AudioContext.prototype.suspend, so an own instance field
    // would shadow that wrap entirely — a page ctx.suspend() while paused
    // must be recorded by the wrap (thaw-skip), and host suspends must be
    // distinguishable via the wrap's host token.
    suspendCalls = 0;
    async suspend() { this.suspendCalls += 1; this.state = 'suspended'; }
    // resume lives on the PROTOTYPE (no per-instance field): the preload
    // wraps AudioContext.prototype.resume, and an own instance field
    // would shadow that wrap entirely — a page ctx.resume() while paused
    // must be the wrapped no-op, not a direct native call. Native calls
    // are counted here so tests can still prove who resumed whom.
    resumeCalls = 0;
    async resume() { this.resumeCalls += 1; this.state = 'running'; }
    addEventListener = vi.fn();
    createGain() { return { gain: { value: 1 } }; }
  }
  class FakeWebkitAudioContext extends FakeAudioContext {}
  // Round-40 #31: AudioContext whose `state` is a get/set ACCESSOR pair
  // from construction (installed in the ctor body, so it is live before
  // the preload's ctor wrap reads it — a test-side subclass body would
  // run only after the wrap's read inside super()). 'throwing' makes
  // every read throw; the level stays observable via __stateLevel().
  class StateAccessorAudioContext extends FakeAudioContext {
    __stateGets = 0;
    constructor(...args: unknown[]) {
      super(...args);
      let level = 'running';
      const mode = opts.audioContextStateAccessor;
      Object.defineProperty(this, 'state', {
        configurable: true,
        get: () => {
          this.__stateGets += 1;
          if (mode === 'throwing') throw new Error('ctor state getter exploded');
          return level;
        },
        set: (v: string) => { level = v; },
      });
      Object.defineProperty(this, '__stateLevel', { configurable: true, get: () => level });
    }
  }
  const AudioContextCtor = opts.audioContextStateAccessor ? StateAccessorAudioContext : FakeAudioContext;
  // Instrumented native frame functions: the preload binds these at load
  // time, so tests can prove which native handle it cancelled.
  // Faithful native signature check (round-21 #98): a real
  // requestAnimationFrame throws a TypeError SYNCHRONOUSLY for a
  // non-function callback — the preload's delegate branch
  // (`return requestFrame(callback)`) depends on exactly that throw
  // propagating to the page. A permissive fake accepted null silently.
  // Round-42 #93: a vi.fn (same faithful impl) so a leg can throw it ONCE
  // for a REAL function callback (scheduleIdleViaFrame fallback) — the
  // plain fake could only throw for its faithful non-function TypeError.
  const nativeRequest = vi.fn((callback: (time: number) => void) => {
    if (typeof callback !== 'function') {
      throw new TypeError("Failed to execute 'requestAnimationFrame' on 'Window': parameter 1 is not of type 'Function'.");
    }
    pending.set(++next, callback); return next;
  });
  const nativeCancel = vi.fn((handle: number) => { pending.delete(handle); });
  // Native idle-callback pair (round-21 #98): only exposed on win when
  // opts.withIdleCallback, so default pages exercise the preload's
  // rAF-fallback path and opt-in pages exercise the genuine native path
  // (options forwarded, platform-supplied deadline delivered verbatim,
  // native handles cancelled on pause/cancel by identity). Same
  // faithful non-function TypeError as the real platform.
  const pendingIdle = new Map<number, { cb: (deadline: unknown) => void; options: unknown }>();
  let nextIdleHandle = 1000;
  const nativeIdleRequest = vi.fn((cb: (deadline: unknown) => void, options?: unknown) => {
    if (typeof cb !== 'function') {
      throw new TypeError("Failed to execute 'requestIdleCallback' on 'Window': parameter 1 is not of type 'Function'.");
    }
    const handle = ++nextIdleHandle;
    pendingIdle.set(handle, { cb, options });
    return handle;
  });
  const nativeIdleCancel = vi.fn((handle: number) => { pendingIdle.delete(handle); });
  const win = {
    requestAnimationFrame: nativeRequest,
    cancelAnimationFrame: nativeCancel,
    __truongpaper_set_paused(_paused: boolean) {},
    __truongpaper_set_volume(_volume: number) {},
    __truongpaper_apply_web_adjustments(_adj: Record<string, number>) {},
    setTimeout: timeout as (handler: () => void, delay?: number, ...args: unknown[]) => number,
    setInterval: interval as (handler: () => void, delay?: number, ...args: unknown[]) => number,
    clearTimeout: clearTimeoutNative as (handle: number) => void,
    clearInterval: clearIntervalNative as (handle: number) => void,
    AudioNode,
    AudioContext: AudioContextCtor,
    // window.Animation: the preload's play/reverse prototype wrap keys
    // off the global Animation constructor (also provided in the sandbox
    // globals below).
    Animation: FakeAnimation,
  };
  if (opts.withWebkitAudioContext) {
    (win as unknown as Record<string, unknown>).webkitAudioContext = FakeWebkitAudioContext;
  }
  if (opts.withIdleCallback) {
    (win as unknown as Record<string, unknown>).requestIdleCallback = nativeIdleRequest;
    (win as unknown as Record<string, unknown>).cancelIdleCallback = nativeIdleCancel;
  }
  // Round-51 #93: the sandbox DEFINES the host-paused bridge hook the
  // preload notifies (the real webview's later property-listener bridge
  // defines it; the preload looks it up live at notify time). Default
  // recording hook — legs overwrite win.__truongpaper_host_paused_changed
  // with timing/throwing variants as needed.
  const hostPausedNotifications: boolean[] = [];
  (win as unknown as Record<string, unknown>).__truongpaper_host_paused_changed = (next: boolean) => { hostPausedNotifications.push(next); };
  // Round-51 #93: poisonable captured timer global — when set, the
  // win.setTimeout the preload CAPTURES at eval throws on every call
  // (scheduleTimer + idle timeout arms must degrade guarded).
  if (opts.setTimeoutThrows) {
    (win as unknown as Record<string, unknown>).setTimeout = () => { throw new Error('native setTimeout exploded (round-51)'); };
  }
  const rootChildren: unknown[] = [];
  // Document-level iframe fakes (selector-aware below): tests push frame
  // fakes here and the preload's subframe propagation must find them via
  // document.querySelectorAll('iframe') — and ONLY there.
  // Iframe fake: RETAINS its 'load' handlers (the preload registers one
  // per synced frame so later navigations re-sync) and starts EMPTY —
  // its host-control state begins untouched (undefined), so a test can
  // prove the insertion/load sync is what applies paused/volume/
  // adjustments rather than the fake arriving pre-set. Firing load (or
  // replacing the contentWindow, as a navigation does) replays the
  // retained handler against the CURRENT window.
  const makeIframe = () => {
    const loadHandlers: Array<() => void> = [];
    const frame = {
      tagName: 'IFRAME',
      contentWindow: {} as Record<string, unknown>,
      state: undefined as { paused: boolean | undefined; volume: number | undefined; adjustments: unknown } | undefined,
      addEventListener: vi.fn((type: string, handler: () => void) => {
        if (type === 'load') loadHandlers.push(handler);
      }),
      fireLoad() { for (const handler of [...loadHandlers]) handler(); },
      loadHandlerCount() { return loadHandlers.length; },
      replaceContentWindow() {
        const state = { paused: undefined as boolean | undefined, volume: undefined as number | undefined, adjustments: undefined as unknown };
        frame.state = state;
        frame.contentWindow = {
          __truongpaper_set_paused: vi.fn(async (_token: string, value: boolean) => { state.paused = value; }),
          __truongpaper_set_volume: vi.fn(async (_token: string, value: number) => { state.volume = value; }),
          __truongpaper_apply_web_adjustments: vi.fn(async (_token: string, value: unknown) => { state.adjustments = value; }),
        } as Record<string, unknown>;
        return frame.contentWindow;
      },
    };
    frame.replaceContentWindow();
    return frame;
  };
  const documentIframes: Array<ReturnType<typeof makeIframe>> = [];
  // Document-level SMIL SVGs: tests push makeSvg() fakes here and the
  // preload's collectSmilSvgs must find them via
  // document.querySelectorAll('svg') — and ONLY there.
  const documentSvgs: FakeSvg[] = [];
  const makeSvg = (initialTime = 0, initiallyPaused = false) => new FakeSvg(initialTime, initiallyPaused);
  // `children` is the SAME live array the scan reaches via the document
  // element (the preload walks children/childNodes directly now).
  const root = {
    style: {} as Record<string, string>,
    querySelectorAll: (selector?: string) => {
      if (typeof selector === 'string' && selector.includes('iframe')) {
        return rootChildren.filter((el) => (el as { tagName?: unknown }).tagName === 'IFRAME');
      }
      if (typeof selector === 'string' && selector.includes('svg')) {
        return rootChildren.filter((el) => el instanceof FakeSvg);
      }
      if (typeof selector === 'string' && selector.includes('source')) {
        const out: unknown[] = [];
        const seen = new Set<unknown>();
        const walk = (node: unknown): void => {
          if (!node || (typeof node !== 'object' && typeof node !== 'function') || seen.has(node)) return;
          seen.add(node);
          out.push(node);
          try {
            const kids = (node as { children?: unknown }).children;
            if (Array.isArray(kids)) for (const kid of kids) walk(kid);
          } catch {}
        };
        for (const el of rootChildren) walk(el);
        return out.filter((el) => (el as { tagName?: unknown }).tagName === 'SOURCE' || (el as { localName?: unknown }).localName === 'source');
      }
      if (typeof selector === 'string' && (selector.includes('video') || selector.includes('audio'))) {
        const wantVideo = selector.includes('video');
        const wantAudio = selector.includes('audio');
        return rootChildren.filter((el) => el instanceof Media && ((wantVideo && el.tagName === 'VIDEO') || (wantAudio && el.tagName === 'AUDIO')));
      }
      return rootChildren;
    },
    children: rootChildren,
  };
  // Round-42 #93: mutable fault switch for clock-poison legs — the
  // preload binds this now() at load, so the fault is read dynamically
  // ('' healthy, 'throw' explodes). NaN legs just set t = NaN.
  const clock = { t: 0, fault: '', now() { if (this.fault === 'throw') throw new Error('performance clock exploded'); return this.t; } };
  // Fake DocumentTimeline (round-25): a PROTOTYPE currentTime getter riding
  // the real performance clock, like the platform object. Without it the
  // preload's document.timeline.currentTime remap (which looks the getter
  // up on the timeline's prototype) could never execute in this harness.
  class FakeDocumentTimeline {
    get currentTime(): number { return clock.t; }
  }
  // Captured document listeners: tests dispatch real play/animationstart/
  // transitionrun events through the handlers the preload registered.
  // The capture flag is RECORDED (the preload registers these in capture
  // phase so a page handler cannot stopPropagation first, and prunes with
  // the matching flag on shadow roots) — a flag-blind fake could not prove
  // the registrations are capture-phase at all.
  const docHandlers = new Map<string, Array<{ handler: (event: { target: unknown }) => void; capture: boolean }>>();
  const document = {
    addEventListener: vi.fn((type: string, handler: (event: { target: unknown }) => void, options?: boolean | { capture?: boolean }) => {
      const capture = options === true || (typeof options === 'object' && options !== null && options.capture === true);
      docHandlers.set(type, [...(docHandlers.get(type) ?? []), { handler, capture }]);
    }),
    removeEventListener: vi.fn((type: string, handler: (event: { target: unknown }) => void, options?: boolean | { capture?: boolean }) => {
      const capture = options === true || (typeof options === 'object' && options !== null && options.capture === true);
      docHandlers.set(type, (docHandlers.get(type) ?? []).filter((h) => !(h.handler === handler && h.capture === capture)));
    }),
    getAnimations: () => animations,
    // Selector-aware: 'video, audio' sweeps reach the media pair,
    // 'iframe' reaches ONLY the documentIframes list (returning media for
    // an iframe query would make subframe propagation unprovable), '*'
    // reaches everything.
    querySelectorAll: (selector?: string) => {
      if (typeof selector === 'string' && selector.includes('iframe')) return documentIframes;
      if (typeof selector === 'string' && selector.includes('svg')) return [...documentSvgs];
      if (typeof selector === 'string' && selector.includes('source')) {
        // Real <source> elements only (children of the media fixtures /
        // rootChildren subtrees) — previously this fell through to the
        // media pair, making the preload's document-wide source scan
        // (wrapChildSourceAttrMaps) unreachable in this harness.
        const out: unknown[] = [];
        const seen = new Set<unknown>();
        const walk = (node: unknown): void => {
          if (!node || (typeof node !== 'object' && typeof node !== 'function') || seen.has(node)) return;
          seen.add(node);
          out.push(node);
          try {
            const kids = (node as { children?: unknown }).children;
            if (Array.isArray(kids)) for (const kid of kids) walk(kid);
          } catch {}
        };
        for (const el of [playing, idle, ...rootChildren]) walk(el);
        return out.filter((el) => (el as { tagName?: unknown }).tagName === 'SOURCE' || (el as { localName?: unknown }).localName === 'source');
      }
      if (typeof selector === 'string' && (selector.includes('video') || selector.includes('audio'))) {
        // Tag-respecting: a video-ONLY query returns only the <video>
        // fixture, audio-only only the <audio> one; the preload's combined
        // 'video, audio' sweep still gets both.
        const wantVideo = selector.includes('video');
        const wantAudio = selector.includes('audio');
        return [playing, idle].filter((el) => (wantVideo && el.tagName === 'VIDEO') || (wantAudio && el.tagName === 'AUDIO'));
      }
      if (selector === '*') return [...rootChildren, playing, idle, ...documentIframes];
      return [playing, idle];
    },
    documentElement: root,
    timeline: new FakeDocumentTimeline(),
  };
  if (opts.nullDocumentElement) {
    // Document-start injection before the parser creates <html>: the
    // preload's first install attempt finds no root element and must
    // defer (MutationObserver on document + DOMContentLoaded backstop).
    (document as { documentElement: unknown }).documentElement = null;
  }
  // Round-43 #93: throwing documentElement getter rig — the install's
  // root read must fail the attempt retryably (latch clear, deferred
  // retry), and healing the getter lets the retry install. The fault
  // switch is mutable so a leg can heal mid-test.
  const documentElementFault = { throws: opts.throwingDocumentElementGetter ?? false, value: (document as { documentElement: unknown }).documentElement };
  if (opts.throwingDocumentElementGetter) {
    Object.defineProperty(document, 'documentElement', {
      configurable: true,
      enumerable: true,
      get() {
        if (documentElementFault.throws) throw new Error('documentElement getter exploded (round-43)');
        return documentElementFault.value;
      },
      set(v: unknown) { documentElementFault.value = v; },
    });
  }
  const wall = { t: 1_700_000_000_000, fault: '' };
  const date = { now: () => { if (wall.fault === 'throw') throw new Error('date clock exploded'); return wall.t; } };
  // Optional real-constructor sandbox members, fresh per page() call so the
  // preload wrapping Event.prototype.timeStamp / replacing window.Date for
  // this page cannot leak into another page's sandbox:
  //  - realDate: window.Date is a genuine Date subclass whose static now()
  //    reads the fake wall clock (the preload's FrozenDate branch);
  //  - withEvent: a genuine Event-shaped class with a wrappable timeStamp
  //    getter stamped from the fake performance clock.
  let FakeDateClass: (new (...args: never[]) => Date) & { now: () => number } | undefined;
  let FakeEventClass: (new (type: string, stamp: number) => { readonly type: string; readonly timeStamp: number }) | undefined;
  if (opts.realDate) {
    class FakeDate extends Date {
      static now() { return wall.t; }
      constructor(...args: unknown[]) { super(...(args as [number])); }
    }
    FakeDateClass = FakeDate as unknown as typeof FakeDateClass;
    (win as unknown as Record<string, unknown>).Date = FakeDate;
  }
  if (opts.withEvent) {
    class FakeEvent {
      constructor(readonly type: string, private readonly stamp: number) {}
      get timeStamp() { return this.stamp; }
    }
    FakeEventClass = FakeEvent as unknown as typeof FakeEventClass;
    (win as unknown as Record<string, unknown>).Event = FakeEvent;
  }
  const hostControls = ['__truongpaper_set_paused', '__truongpaper_set_volume', '__truongpaper_apply_web_adjustments'];
  // The sandbox window is a Proxy: the preload defines its host controls
  // non-writable/non-configurable (a wallpaper must not overwrite them),
  // which would make the test facade's token-prepending wrapper illegal
  // under the Proxy invariants. Intercepting defineProperty for just those
  // names keeps them assignable in the sandbox; the real webview is
  // unaffected. The captured raw functions below are still the originals.
  const sandboxWindow = new Proxy(win, {
    defineProperty(target, prop, descriptor) {
      if (typeof prop === 'string' && hostControls.includes(prop)) {
        return Reflect.defineProperty(target, prop, { ...descriptor, configurable: true, writable: true });
      }
      return Reflect.defineProperty(target, prop, descriptor);
    },
    get(target, prop) {
      const value = Reflect.get(target, prop, target);
      if (typeof prop === 'string' && hostControls.includes(prop) && typeof value === 'function') {
        return (...args: unknown[]) => (value as (...a: unknown[]) => void)('test-host-token', ...args);
      }
      return value;
    },
  });
  // rawWindow: hand the preload the plain win object (no Proxy descriptor
  // rewriting), so non-writable/non-configurable host-control definitions
  // land exactly as they would in a real webview.
  // Seed the injected host token BEFORE the preload evaluates, exactly like
  // the backend prepends it to the init script.
  let preHost: InstanceType<typeof FakeElement> | undefined;
  let preShadow: FakeShadowRoot | undefined;
  if (opts.withPreExistingShadow) {
    preHost = new FakeElement();
    preShadow = preHost.attachShadow({ mode: 'open' });
    rootChildren.push(preHost);
  }
  if (opts.withPreExistingClosedShadow) {
    preHost = new FakeElement();
    preShadow = preHost.attachShadow({ mode: 'closed' });
    rootChildren.push(preHost);
  }
  // A frame already in the document BEFORE the preload evaluates: the
  // install-time scan (subframeWindows().forEach(syncInsertedSubframe))
  // must sync it without any insertion record ever firing.
  let preIframe: ReturnType<typeof makeIframe> | undefined;
  if (opts.withPreExistingIframe) {
    preIframe = makeIframe();
    documentIframes.push(preIframe);
    rootChildren.push(preIframe);
  }
  if (opts.injectedToken !== undefined) {
    (win as unknown as Record<string, unknown>).__truongpaper_injected_host_token = opts.injectedToken;
  }
  // Round-43 #93: throwing volume-descriptor rig — the sandbox
  // HTMLMediaElement's prototype is a Proxy whose
  // getOwnPropertyDescriptor trap throws ONLY for 'volume' (every other
  // property forwards, so the preload's other prototype wraps still
  // install on the real Media.prototype). The preload's guarded
  // descriptor read must degrade to "no trap, no sync" instead of
  // unwinding the IIFE.
  let sandboxMediaElement: typeof Media = Media;
  if (opts.volumeDescriptorThrows) {
    // Round-44 #93: the fixtures must sit ON the throwing proxy's
    // prototype chain — `instanceof` compares prototype OBJECTS by
    // identity, and the plain Media.prototype chain never contains
    // the proxy, so every `instanceof HTMLMediaElement` gate in the
    // preload was false for the fixtures and the leg passed
    // vacuously (it never exercised the wraps). The getPrototypeOf
    // trap returns the target itself so the chain is
    // instance → throwingProto → Media.prototype → EventTarget…:
    // BOTH `instanceof FakeMediaCtor` (preload) and `instanceof
    // Media` (this harness's selector filters) then hold.
    const throwingProto = new Proxy(Media.prototype, {
      getOwnPropertyDescriptor(target, prop) {
        if (prop === 'volume') throw new Error('volume descriptor exploded (round-43)');
        return Reflect.getOwnPropertyDescriptor(target, prop);
      },
      getPrototypeOf(target) { return target; },
    });
    const FakeMediaCtor = function (this: unknown) { return Reflect.construct(Media, [], FakeMediaCtor as unknown as typeof Media); } as unknown as typeof Media;
    FakeMediaCtor.prototype = throwingProto;
    sandboxMediaElement = FakeMediaCtor;
    Object.setPrototypeOf(playing, throwingProto);
    Object.setPrototypeOf(idle, throwingProto);
  }
  runInNewContext(preload, { window: opts.rawWindow ? win : sandboxWindow, document, HTMLMediaElement: sandboxMediaElement, AudioNode, Element: FakeElement, AudioContext: AudioContextCtor, Animation: FakeAnimation, SVGSVGElement: FakeSVGSVGElement, Attr: FakeAttr, HTMLSourceElement: FakeSourceElement, performance: clock, Date: FakeDateClass ?? date, Event: FakeEventClass, MutationObserver: FakeMutationObserver });
  // Host controls are token-gated (the wallpaper's own scripts must not be able to
  // unpause/unmute themselves): authenticate like the Rust bridge does, then wrap the
  // controls so existing call sites keep their pre-token signatures. The raw
  // (unwrapped) controls are exposed for the gating test. With
  // authenticate=false the token is never set, leaving the pre-auth state the
  // null-token test pins.
  const hostToken = 'test-host-token';
  const raw: Record<string, (...args: never[]) => void> = {};
  const w = win as unknown as Record<string, unknown>;
  for (const name of hostControls) {
    const orig = w[name];
    if (typeof orig === 'function') {
      raw[name] = orig as (...args: never[]) => void;
    }
  }
  if (authenticate && typeof w.__truongpaper_set_host_token === 'function') {
    (w.__truongpaper_set_host_token as (t: string) => void)(hostToken);
  }
  // Tests drive the controls through the sandbox-window Proxy (which
  // prepends the host token); `raw` above bypasses it with explicit tokens.
  return {
    win: (opts.rawWindow ? win : sandboxWindow) as unknown as typeof win, playing, idle, animation, reveal, AudioNode, root, clock, wall, date, timeout, interval,
    nativeRequest, nativeCancel, nativeIdleRequest, nativeIdleCancel, pendingIdle, Media, raw, hostToken, timerHandles, clearTimeoutNative, clearIntervalNative, hostPausedNotifications,
    // Live native rAF pending map: lets a test capture a native frame
    // callback BEFORE pause cancels its handle, then deliver it stale.
    pendingFrames: pending,
    FakeElement, FakeAudioContext, FakeWebkitAudioContext, FakeAnimation, FakeDateClass, FakeEventClass,
    FakeShadowRoot, FakeMutationObserver, mutationObservers, observerFaults, documentElementFault, preHost, preShadow, preIframe,
    FakeAttr, FakeSourceElement, documentIframes, makeIframe, document, documentSvgs, makeSvg, FakeSvg, FakeSVGSVGElement,
    latestTimer() {
      return [...timerHandles.entries()].at(-1) as [number, { cb: unknown; delay?: number; args: unknown[] }] | undefined;
    },
    fireTimerHandle(handle: number) {
      const entry = timerHandles.get(handle);
      if (!entry) return;
      timerHandles.delete(handle);
      (entry.cb as (...a: unknown[]) => void)(...entry.args);
    },
    fire(type: string, target: unknown, path?: unknown[]) {
      const event = path ? { target, composedPath: () => path } : { target };
      for (const entry of docHandlers.get(type) ?? []) (entry.handler as (e: unknown) => void)(event);
    },
    // Live document-listener registry (type -> [{handler, capture}]): lets
    // a test assert the preload's registrations are capture-phase.
    documentListeners: docHandlers,
    frame(time: number) {
      for (const [id, callback] of [...pending]) {
        if (pending.delete(id)) callback(time);
      }
    },
  };
}

it('freezes canvas frames, animations and playing media, then resumes the same work', async () => {
  const { win, frame, playing, idle, animation } = page();
  const drawReceivers: unknown[] = [];
  const draw = vi.fn(function (this: unknown) { drawReceivers.push(this); });
  const cancelled = vi.fn();
  await playing.play();
  win.requestAnimationFrame(draw);
  const cancelledId = win.requestAnimationFrame(cancelled);
  win.__truongpaper_set_paused(true);
  frame(100);
  expect(draw).not.toHaveBeenCalled();
  expect(animation.playState).toBe('paused');
  expect(playing.paused).toBe(true); // the playing media itself is frozen, not just its frames

  win.cancelAnimationFrame(cancelledId);
  win.__truongpaper_set_paused(false);
  frame(200);
  expect(draw).toHaveBeenCalledExactlyOnceWith(200);
  // The delivered frame callback runs with `this` === window (the spec's
  // callback receiver), via the preload's .call(window, ...) — a plain
  // callback(time) invocation would leave `this` undefined/global here.
  expect(drawReceivers).toEqual([win]);
  expect(cancelled).not.toHaveBeenCalled();
  expect(animation.playState).toBe('running');
  expect(playing.paused).toBe(false);
  expect(idle.paused).toBe(true);
});

it('harness media selector respects tagName: video-only returns only the video fixture, audio-only only audio, combined both', () => {
  const p = page();
  expect(p.document.querySelectorAll('video')).toEqual([p.playing]);
  expect(p.document.querySelectorAll('audio')).toEqual([p.idle]);
  expect(p.document.querySelectorAll('video, audio')).toEqual([p.playing, p.idle]);
  // And 'svg' returns the SMIL registry (empty before any svg is added),
  // never the media fixtures.
  expect(p.document.querySelectorAll('svg')).toEqual([]);
});

it('SMIL: SVGs from document.querySelectorAll(\'svg\') are host-paused and resumed at their captured time; a PAGE-paused SVG is left alone', () => {
  const p = page();
  const { win } = p;
  const svg = p.makeSvg(2.5);
  p.documentSvgs.push(svg);
  const pagePaused = p.makeSvg(9, true);
  p.documentSvgs.push(pagePaused);
  win.__truongpaper_set_paused(true);
  expect(svg.pauseCalls).toBe(1);
  expect(svg.animationsPaused()).toBe(true);
  expect(pagePaused.pauseCalls).toBe(0); // already page-paused: host leaves it
  win.__truongpaper_set_paused(false);
  expect(svg.setTimeCalls).toEqual([2.5]); // resumed at the captured time
  expect(svg.unpauseCalls).toBe(1);
  expect(svg.animationsPaused()).toBe(false);
  expect(pagePaused.unpauseCalls).toBe(0);
  expect(pagePaused.setTimeCalls).toEqual([]);
});

it('round-30 #21: an animation whose play() THROWS at thaw does not abort the thaw — remaining animations play, SMIL resumes, pause wraps unwrap', () => {
  const p = page();
  const { win, animation } = p;
  // A second, well-behaved document animation pushed AFTER `animation`
  // in getAnimations() order, plus an SMIL svg: if the thaw loop aborted
  // at the throwing entry, these (and unwrapping) never happen.
  const otherAnim = {
    id: 'thaw-other-anim',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  (p.document.getAnimations() as unknown[]).push(otherAnim);
  const svg = p.makeSvg(3.5);
  p.documentSvgs.push(svg);
  const origPlay = animation.play;
  const origPause = animation.pause;
  const origOtherPause = otherAnim.pause;
  // The stale entry: play() throws at thaw (e.g. timeline === null).
  animation.play = () => { throw new Error('play() rejected: timeline is null'); };
  win.__truongpaper_set_paused(true);
  expect(animation.playState).toBe('paused'); // host-paused + tracked
  expect(otherAnim.playState).toBe('paused');
  expect(svg.animationsPaused()).toBe(true);
  win.__truongpaper_set_paused(false);
  // Thaw continued past the throwing entry:
  expect(otherAnim.playState).toBe('running'); // remaining animation played
  expect(svg.setTimeCalls).toEqual([3.5]); // SMIL resumed at captured time
  expect(svg.unpauseCalls).toBe(1);
  expect(svg.animationsPaused()).toBe(false);
  // Pause wraps unwrapped (original own pause methods restored):
  expect(animation.pause).toBe(origPause);
  expect(otherAnim.pause).toBe(origOtherPause);
  // The stale entry is dropped, not a permanent wedge: with a working
  // play() restored and the page running it again, a fresh pause/thaw
  // cycle tracks and replays it normally.
  animation.play = origPlay;
  animation.play();
  expect(animation.playState).toBe('running');
  win.__truongpaper_set_paused(true);
  expect(animation.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  expect(animation.playState).toBe('running');
});

it('SMIL insertion while paused: a newly inserted <svg> is paused by the observer callback and resumed with the rest', () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_set_paused(true);
  const late = p.makeSvg(7);
  p.documentSvgs.push(late);
  // Insertion record (addedNodes + target): the shared observer callback
  // runs pauseSmilAnimations, which must reach the late SVG via the
  // document 'svg' query.
  p.mutationObservers[0].cb([{ target: p.root, addedNodes: [late] }]);
  expect(late.pauseCalls).toBe(1);
  expect(late.animationsPaused()).toBe(true);
  win.__truongpaper_set_paused(false);
  expect(late.setTimeCalls).toEqual([7]);
  expect(late.unpauseCalls).toBe(1);
});

it('rIC NATIVE path (sandbox pair exposed): options forward verbatim, the platform deadline is delivered by identity, cancel reaches the native handle', () => {
  const p = page(true, { withIdleCallback: true });
  const { win } = p;
  const ric = (win as unknown as Record<string, unknown>).requestIdleCallback as (cb: (d: unknown) => void, o?: unknown) => number;
  const cic = (win as unknown as Record<string, unknown>).cancelIdleCallback as (id: number) => void;
  const seen: Array<{ deadline: unknown; receiver: unknown }> = [];
  const cb = vi.fn(function (this: unknown, deadline: unknown) { seen.push({ deadline, receiver: this }); });
  const id = ric(cb, { timeout: 123 });
  expect(typeof id).toBe('number');
  // Exactly one native schedule, options object forwarded BY IDENTITY.
  expect(p.nativeIdleRequest).toHaveBeenCalledTimes(1);
  const options = { timeout: 456 };
  const id2 = ric(cb, options);
  expect(p.nativeIdleRequest.mock.calls[1][1]).toBe(options);
  expect(p.pendingIdle.size).toBe(2);
  // Deliver the SECOND natively with a platform deadline CARRYING a
  // timeStamp (round-27 #12): the wrap must remap THAT stamp through the
  // page clock — a stamp-less fake let the delivery-instant fallback pass
  // indistinguishable. Delivery happens at page clock 100.
  p.clock.t = 100;
  const platformDeadline = { didTimeout: false, timeStamp: 11234, timeRemaining: () => 7 };
  const [handle2] = [...p.pendingIdle.keys()].slice(-1);
  const entry2 = p.pendingIdle.get(handle2)!;
  entry2.cb(platformDeadline);
  expect(cb).toHaveBeenCalledTimes(1);
  // Round-26/27: the platform deadline is WRAPPED onto the page clock, not
  // delivered by identity — didTimeout passes through, timeStamp is the
  // platform stamp remapped through pageClock (11234 at rate 1 / offset 0,
  // NOT the delivery instant 100 and NOT the raw clock), and
  // timeRemaining counts down in page ms from the platform budget (7ms
  // here) as the PAGE clock advances — a constant-7 fake would fail.
  const deliveredDeadline = seen[0].deadline as { didTimeout: boolean; timeStamp: number; timeRemaining: () => number };
  expect(seen[0].deadline).not.toBe(platformDeadline);
  expect(deliveredDeadline.didTimeout).toBe(false);
  expect(deliveredDeadline.timeStamp).toBe(11234);
  expect(deliveredDeadline.timeRemaining()).toBe(7);
  p.clock.t = 103;
  expect(deliveredDeadline.timeRemaining()).toBe(4); // decreases with the page clock
  p.clock.t = 106;
  expect(deliveredDeadline.timeRemaining()).toBe(1);
  p.clock.t = 107;
  expect(deliveredDeadline.timeRemaining()).toBe(0);
  p.clock.t = 500;
  expect(deliveredDeadline.timeRemaining()).toBe(0); // floored, never negative
  expect(seen[0].receiver).toBe(win);
  // Cancel the first: the NATIVE cancel receives its native handle, and
  // a stale native delivery afterwards never reaches the page callback.
  const [handle1] = [...p.pendingIdle.keys()];
  const staleCb = p.pendingIdle.get(handle1)!.cb;
  cic(id);
  expect(p.nativeIdleCancel).toHaveBeenCalledWith(handle1);
  expect(p.pendingIdle.has(handle1)).toBe(false);
  staleCb(platformDeadline);
  expect(cb).toHaveBeenCalledTimes(1);
  void id2;
  // Round-29 #19: native didTimeout=TRUE delivery passes through the
  // wrap verbatim (not hardcoded false): a platform timeout deadline is
  // still wrapped (identity differs, stamp remapped, budget counted
  // down) but its didTimeout flag survives.
  const seenTimeout: Array<{ didTimeout: boolean; timeStamp: number; timeRemaining: () => number }> = [];
  const cbTimeout = vi.fn((deadline: unknown) => { seenTimeout.push(deadline as { didTimeout: boolean; timeStamp: number; timeRemaining: () => number }); });
  ric(cbTimeout, { timeout: 10 });
  const [handleT] = [...p.pendingIdle.keys()].slice(-1);
  const entryT = p.pendingIdle.get(handleT)!;
  const timeoutDeadline = { didTimeout: true, timeStamp: 777, timeRemaining: () => 0 };
  entryT.cb(timeoutDeadline);
  expect(cbTimeout).toHaveBeenCalledTimes(1);
  expect(seenTimeout[0]).not.toBe(timeoutDeadline);
  expect(seenTimeout[0].didTimeout).toBe(true);
  expect(seenTimeout[0].timeStamp).toBe(777);
  expect(seenTimeout[0].timeRemaining()).toBe(0);
});

it('round-35: rIC native request THROWS → scheduleIdle falls back to the frame path (callback still delivered; cancel reaches the frame)', () => {
  const p = page(true, { withIdleCallback: true });
  const { win } = p;
  const ric = (win as unknown as Record<string, unknown>).requestIdleCallback as (cb: (d: unknown) => void, o?: unknown) => number;
  const cic = (win as unknown as Record<string, unknown>).cancelIdleCallback as (id: number) => void;
  // The native platform pair EXISTS but its request throws (exotic
  // engine): scheduleIdle's catch must re-schedule via frame instead of
  // stranding the callback or propagating out of requestIdleCallback.
  p.nativeIdleRequest.mockImplementationOnce(() => { throw new Error('native rIC unavailable'); });
  const deadlines: Array<{ didTimeout: boolean }> = [];
  const cb = vi.fn((d: unknown) => { deadlines.push(d as { didTimeout: boolean }); });
  let id!: number;
  expect(() => { id = ric(cb, { timeout: 123 }); }).not.toThrow();
  expect(typeof id).toBe('number');
  expect(p.nativeIdleRequest).toHaveBeenCalledTimes(1); // the throwing attempt
  expect(p.pendingIdle.size).toBe(0); // native never registered it
  expect(cb).not.toHaveBeenCalled();
  expect(p.pendingFrames.size).toBeGreaterThan(0); // frame fallback armed
  p.frame(100);
  expect(cb).toHaveBeenCalledTimes(1);
  expect(deadlines[0].didTimeout).toBe(false);
  // A second throwing-native entry cancelled while frame-scheduled: the
  // cancel reaches the FRAME handle (no native idle to cancel), and the
  // callback never fires.
  p.nativeIdleRequest.mockImplementationOnce(() => { throw new Error('native rIC unavailable'); });
  const cb2 = vi.fn();
  const id2 = ric(cb2);
  expect(p.pendingFrames.size).toBeGreaterThan(0);
  cic(id2);
  expect(p.pendingFrames.size).toBe(0);
  p.frame(200);
  expect(cb2).not.toHaveBeenCalled();
  // Once the Once-throws are consumed the native path works again.
  ric(vi.fn());
  expect(p.pendingIdle.size).toBe(1);
});

it('rIC FALLBACK path (no native pair): synthetic deadline counts down from the frame budget; options.timeout beats a throttled frame', () => {
  const p = page();
  const { win } = p;
  const ric = (win as unknown as Record<string, unknown>).requestIdleCallback as (cb: (d: { didTimeout: boolean; timeRemaining: () => number }) => void, o?: unknown) => number;
  const deadlines: Array<{ didTimeout: boolean; timeRemaining: () => number }> = [];
  const cb = vi.fn((deadline: { didTimeout: boolean; timeRemaining: () => number }) => { deadlines.push(deadline); });
  ric(cb);
  // No native pair: scheduled through the captured native rAF (one
  // pending native frame), NOT delivered synchronously.
  expect(cb).not.toHaveBeenCalled();
  expect(p.pendingFrames.size).toBeGreaterThan(0);
  p.frame(100);
  expect(cb).toHaveBeenCalledTimes(1);
  expect(deadlines[0].didTimeout).toBe(false);
  // Deadline budget: frame timestamp (100) + 50ms; timeRemaining reads
  // the (fake) native performance clock live — 50 at clock 0 (clamped),
  // counting down as the clock advances, floored at 0. A constant-50
  // fake deadline would fail the countdown legs.
  p.clock.t = 120;
  expect(deadlines[0].timeRemaining()).toBe(30);
  p.clock.t = 149;
  expect(deadlines[0].timeRemaining()).toBe(1);
  p.clock.t = 500;
  expect(deadlines[0].timeRemaining()).toBe(0);
  // Timeout race: a fallback entry with {timeout} whose frame never
  // arrives is delivered by the NATIVE timer with didTimeout=true and
  // timeRemaining()===0 — and the losing frame is cancelled.
  const cb2 = vi.fn((deadline: { didTimeout: boolean; timeRemaining: () => number }) => { deadlines.push(deadline); });
  ric(cb2, { timeout: 30 });
  const [timerHandle, timerEntry] = p.latestTimer()!;
  expect(timerEntry.delay).toBe(30);
  // The fallback entry has exactly one native frame in flight, whose
  // handle is captured so the timeout win can be checked against the
  // NATIVE cancel (not just the absence of a second callback below).
  const fallbackFrameHandle = [...p.pendingFrames.keys()].at(-1)!;
  expect(p.pendingFrames.has(fallbackFrameHandle)).toBe(true);
  p.nativeCancel.mockClear();
  p.fireTimerHandle(timerHandle);
  expect(cb2).toHaveBeenCalledTimes(1);
  expect(deadlines.at(-1)!.didTimeout).toBe(true);
  expect(deadlines.at(-1)!.timeRemaining()).toBe(0);
  // Timeout won the race: the losing native frame was CANCELLED with its
  // exact handle (pending count drops to zero for this entry) — a
  // missing cancel would leave the frame queued to fire cb2 again.
  expect(p.nativeCancel).toHaveBeenCalledWith(fallbackFrameHandle);
  expect(p.pendingFrames.has(fallbackFrameHandle)).toBe(false);
  expect(p.pendingFrames.size).toBe(0);
  // The frame that lost the race was cancelled natively: delivering
  // frames now must not re-call either callback.
  p.frame(200);
  expect(cb).toHaveBeenCalledTimes(1);
  expect(cb2).toHaveBeenCalledTimes(1);
});

it('rIC pause-freeze-thaw (fallback): queued while paused (native frame cancelled, timeout budget not consumed), delivered once at thaw', () => {
  const p = page();
  const { win } = p;
  const ric = (win as unknown as Record<string, unknown>).requestIdleCallback as (cb: (d: { didTimeout: boolean; timeRemaining: () => number }) => void, o?: unknown) => number;
  const cb = vi.fn();
  ric(cb, { timeout: 30 });
  const [handleBeforePause, entryBeforePause] = p.latestTimer()!;
  expect(entryBeforePause.delay).toBe(30);
  win.__truongpaper_set_paused(true);
  // Paused: the native frame and the timeout timer are both stood down.
  expect(p.pendingFrames.size).toBe(0);
  expect(p.timerHandles.has(handleBeforePause)).toBe(false);
  // A stale timeout-task delivery (captured before the pause) is
  // generation-invalidated: not delivered, not consumed.
  (entryBeforePause.cb as () => void)();
  expect(cb).not.toHaveBeenCalled();
  p.frame(1000);
  expect(cb).not.toHaveBeenCalled();
  win.__truongpaper_set_paused(false);
  // Thaw reschedules via a fresh native frame AND re-arms the timeout:
  // the paused stretch consumed none of the 30ms budget.
  expect(p.pendingFrames.size).toBeGreaterThan(0);
  const [, entryAfterThaw] = p.latestTimer()!;
  expect(entryAfterThaw.delay).toBe(30);
  p.frame(200);
  expect(cb).toHaveBeenCalledTimes(1);
  expect((cb.mock.calls[0][0] as { didTimeout: boolean }).didTimeout).toBe(false);
});

it('rIC pause-freeze-thaw (native): pause cancels the native handle, stale native delivery is held, thaw reschedules natively and delivers', () => {
  const p = page(true, { withIdleCallback: true });
  const { win } = p;
  const ric = (win as unknown as Record<string, unknown>).requestIdleCallback as (cb: (d: unknown) => void, o?: unknown) => number;
  const cb = vi.fn();
  ric(cb);
  const [handle1, entry1] = [...p.pendingIdle.entries()][0];
  const staleCb = entry1.cb;
  win.__truongpaper_set_paused(true);
  expect(p.nativeIdleCancel).toHaveBeenCalledWith(handle1);
  expect(p.pendingIdle.size).toBe(0);
  // Stale native delivery while paused: held queued, NOT delivered.
  staleCb({ didTimeout: false, timeRemaining: () => 9 });
  expect(cb).not.toHaveBeenCalled();
  win.__truongpaper_set_paused(false);
  // Thaw reschedules natively (a NEW native call/handle).
  expect(p.nativeIdleRequest).toHaveBeenCalledTimes(2);
  expect(p.pendingIdle.size).toBe(1);
  const [handle2, entry2] = [...p.pendingIdle.entries()][0];
  expect(handle2).not.toBe(handle1);
  const platformDeadline = { didTimeout: false, timeStamp: 4242, timeRemaining: () => 3 };
  entry2.cb(platformDeadline);
  expect(cb).toHaveBeenCalledTimes(1);
  // Wrapped onto the page clock (round-26/27), not delivered by identity:
  // didTimeout passes through, the platform timeStamp remaps through
  // pageClock (4242 here — the clock sits at 0), and timeRemaining counts
  // down from the 3ms platform budget as the page clock advances.
  const delivered = cb.mock.calls[0][0] as { didTimeout: boolean; timeStamp: number; timeRemaining: () => number };
  expect(cb.mock.calls[0][0]).not.toBe(platformDeadline);
  expect(delivered.didTimeout).toBe(false);
  expect(delivered.timeStamp).toBe(4242);
  expect(delivered.timeRemaining()).toBe(3);
  p.clock.t = 2;
  expect(delivered.timeRemaining()).toBe(1);
  p.clock.t = 3;
  expect(delivered.timeRemaining()).toBe(0);
});

it('non-function callbacks: rAF delegates to the native (TypeError propagates, nothing queued); rIC throws its own TypeError without a native pair and delegates with one', () => {
  const p = page();
  const { win } = p;
  const raf = win.requestAnimationFrame as unknown as (cb: unknown) => number;
  // Delegate branch: a non-function goes straight to the captured native
  // requestFrame, whose faithful TypeError surfaces synchronously and
  // NO preload frame entry is queued (pendingFrames gains nothing).
  expect(() => raf(null)).toThrow(TypeError);
  expect(() => raf(null)).toThrow(/parameter 1 is not of type 'Function'/);
  expect(() => raf(undefined)).toThrow(TypeError);
  expect(p.pendingFrames.size).toBe(0);
  // rIC without a native pair: the preload throws the platform-shaped
  // TypeError itself.
  const ric = (win as unknown as Record<string, unknown>).requestIdleCallback as (cb: unknown, o?: unknown) => number;
  // (The preload throws from inside the vm sandbox, so its TypeError is
  // cross-realm: instanceof fails — pin name + message instead.)
  let ricError: unknown;
  try { ric(null); } catch (err) { ricError = err; }
  expect((ricError as Error)?.name).toBe('TypeError');
  expect(String((ricError as Error)?.message)).toMatch(/requestIdleCallback.*parameter 1 is not of type 'Function'/);
  expect(() => ric('nope')).toThrow(/parameter 1 is not of type 'Function'/);
  // With a native pair: the non-function DELEGATES to native (which
  // throws its own TypeError) — the preload must not queue an entry.
  const p2 = page(true, { withIdleCallback: true });
  const ric2 = (p2.win as unknown as Record<string, unknown>).requestIdleCallback as (cb: unknown, o?: unknown) => number;
  expect(() => ric2(null)).toThrow(TypeError);
  expect(p2.nativeIdleRequest).toHaveBeenCalledTimes(1); // the delegate call itself
  expect(p2.pendingIdle.size).toBe(0);
});

it('SMIL page-call wraps (SVGSVGElement exposed): a page unpauseAnimations() while host-paused re-pauses; a setCurrentTime seek while paused becomes the thaw record', () => {
  const p = page();
  const { win } = p;
  // The prototype wraps actually installed in the sandbox (the constructor
  // is now exposed): all three SMIL methods carry the wrapped marker.
  const proto = p.FakeSVGSVGElement.prototype as unknown as Record<string, { __truongpaperWrapped?: boolean }>;
  expect(proto.unpauseAnimations.__truongpaperWrapped).toBe(true);
  expect(proto.pauseAnimations.__truongpaperWrapped).toBe(true);
  expect(proto.setCurrentTime.__truongpaperWrapped).toBe(true);
  const svg = p.makeSvg(2.5);
  p.documentSvgs.push(svg);
  win.__truongpaper_set_paused(true);
  expect(svg.pauseCalls).toBe(1);
  expect(svg.animationsPaused()).toBe(true);
  // PAGE unpause while host-paused: the native unpause runs (counter
  // moves) but the wrap immediately re-pauses — the timeline must not
  // resume behind the host's back. Without the wrap this stayed running.
  svg.unpauseAnimations();
  expect(svg.unpauseCalls).toBe(1);
  expect(svg.pauseCalls).toBe(2); // the wrap's native re-pause
  expect(svg.animationsPaused()).toBe(true);
  // PAGE seek while paused: setCurrentTime(9) lands natively and the wrap
  // updates the host record to 9. Prove the RECORD (not just the live
  // clock) carries 9 by breaking getCurrentTime before the thaw: resume
  // falls back to the record, so the thaw seeks to 9 — a record still
  // holding the pre-pause 2.5 would seek there instead.
  svg.setCurrentTime(9);
  expect(svg.setTimeCalls).toEqual([9]);
  expect(svg.getCurrentTime()).toBe(9);
  (svg as unknown as Record<string, unknown>).getCurrentTime = () => { throw new Error('clock gone'); };
  win.__truongpaper_set_paused(false);
  expect(svg.setTimeCalls).toEqual([9, 9]); // thaw seeked to the wrapped record
  expect(svg.unpauseCalls).toBe(2); // page unpause + thaw unpause
  expect(svg.animationsPaused()).toBe(false);
  delete (svg as unknown as Record<string, unknown>).getCurrentTime;
  // PAGE pauseAnimations() while host-paused is the page's own intent and
  // WINS over the host record: the thaw must not unpause it afterwards.
  win.__truongpaper_set_paused(true);
  expect(svg.animationsPaused()).toBe(true);
  const unpauseCallsBeforePagePause = svg.unpauseCalls;
  svg.pauseAnimations();
  win.__truongpaper_set_paused(false);
  expect(svg.unpauseCalls).toBe(unpauseCallsBeforePagePause); // thaw left it alone
  expect(svg.animationsPaused()).toBe(true); // the page's own pause stands
});

it('round-31 #24: SMIL setCurrentTime wrap host-record CONDITION — a page seek on a PAGE-paused svg during host pause creates NO host record (thaw leaves it paused)', () => {
  const p = page();
  const { win } = p;
  // Created already page-paused (pausedLevel=true from birth): the host
  // pause sweep must NOT record it (it never paused it).
  const svg = p.makeSvg(3, true);
  p.documentSvgs.push(svg);
  expect(svg.animationsPaused()).toBe(true);
  win.__truongpaper_set_paused(true);
  expect(svg.pauseCalls).toBe(0); // host pause did not touch the page-paused svg
  // PAGE seek while host-paused: lands natively. The wrap updates the
  // host record ONLY when one exists (`paused && hostPausedSmil.has(this)`
  // — deleting that condition would CREATE a record here and the thaw
  // would seek+unpause this timeline behind the page's back).
  svg.setCurrentTime(7);
  expect(svg.setTimeCalls).toEqual([7]);
  expect(svg.getCurrentTime()).toBe(7);
  win.__truongpaper_set_paused(false);
  expect(svg.unpauseCalls).toBe(0); // no host record → thaw never unpauses it
  expect(svg.setTimeCalls).toEqual([7]); // no thaw seek either
  expect(svg.animationsPaused()).toBe(true); // the page's own pause stands
  // Control: a RUNNING svg host-paused in the same session DOES get a
  // record, and a page seek on it updates that record (thaw seeks to
  // the seeked time and unpauses) — the leg above is the condition's
  // absent-branch, this is its present-branch.
  const running = p.makeSvg(2.5);
  p.documentSvgs.push(running);
  win.__truongpaper_set_paused(true);
  expect(running.animationsPaused()).toBe(true);
  running.setCurrentTime(9);
  win.__truongpaper_set_paused(false);
  expect(running.setTimeCalls).toEqual([9, 9]); // page seek + thaw seek to the updated record
  expect(running.unpauseCalls).toBe(1);
  expect(running.animationsPaused()).toBe(false);
});

it('round-29 #18: SMIL sweep re-pause branch — a recorded-but-RUNNING svg (unwrapped escape) is re-paused by the sweep; thaw resumes at the sweep-captured time', async () => {
  const p = page();
  const { win } = p;
  const svg = p.makeSvg(2.5);
  p.documentSvgs.push(svg);
  win.__truongpaper_set_paused(true);
  expect(svg.pauseCalls).toBe(1);
  expect(svg.animationsPaused()).toBe(true);
  // Escape through a path the prototype wrap cannot see (the branch's
  // raison d'être): the timeline is in fact RUNNING again and its clock
  // advanced to 4.25, while the host record still holds the pause-time
  // 2.5. Simulated at the fake's native slots (pausedLevel/timeLevel) —
  // no wrapped prototype method is involved.
  const slots = svg as unknown as Record<string, unknown>;
  slots.pausedLevel = false;
  slots.timeLevel = 4.25;
  expect(svg.animationsPaused()).toBe(false);
  // A sweep while host-paused (observer callback) must re-pause the
  // escapee instead of skipping recorded svgs forever, refreshing the
  // record to the escaped clock (4.25).
  p.mutationObservers[0].cb([{ target: p.root, addedNodes: [] }]);
  expect(svg.pauseCalls).toBe(2); // host pause + sweep re-pause
  expect(svg.animationsPaused()).toBe(true);
  // Thaw resumes with the record/time intact: break getCurrentTime so
  // resume falls back to the RECORD — it must seek to the sweep-captured
  // 4.25 (not the stale pause-time 2.5, and not skip the re-paused svg).
  slots.getCurrentTime = () => { throw new Error('clock gone'); };
  win.__truongpaper_set_paused(false);
  expect(svg.setTimeCalls).toEqual([4.25]);
  expect(svg.unpauseCalls).toBe(1);
  expect(svg.animationsPaused()).toBe(false);
  delete slots.getCurrentTime;
});

it('round-27 #9: SMIL thaw RETENTION — setCurrentTime throwing at thaw keeps the host record; a second thaw unpauses', () => {
  const p = page();
  const { win } = p;
  const svg = p.makeSvg(2.5);
  p.documentSvgs.push(svg);
  win.__truongpaper_set_paused(true);
  expect(svg.pauseCalls).toBe(1);
  expect(svg.animationsPaused()).toBe(true);
  // setCurrentTime throws ONCE at the thaw (own property shadowing the
  // wrapped prototype method; delegation resumes on later calls).
  let setAttempts = 0;
  const protoSet = p.FakeSVGSVGElement.prototype.setCurrentTime;
  (svg as unknown as Record<string, unknown>).setCurrentTime = (t: number) => {
    setAttempts += 1;
    if (setAttempts === 1) throw new Error('setCurrentTime exploded');
    return protoSet.call(svg, t);
  };
  win.__truongpaper_set_paused(false);
  // First thaw: the seek threw BEFORE unpause — timeline still paused, no
  // native seek recorded, and (the pin) the host record is RETAINED:
  // deleting it up front would lose the timeline forever.
  expect(setAttempts).toBe(1);
  expect(svg.setTimeCalls).toEqual([]);
  expect(svg.unpauseCalls).toBe(0);
  expect(svg.animationsPaused()).toBe(true);
  // Re-pause (record already present: the sweep keeps it) then thaw again:
  // the retained record retries the whole resume and now unpauses.
  win.__truongpaper_set_paused(true);
  expect(svg.animationsPaused()).toBe(true);
  win.__truongpaper_set_paused(false);
  expect(setAttempts).toBe(2);
  expect(svg.setTimeCalls).toEqual([2.5]); // resumed at the retained record time
  expect(svg.unpauseCalls).toBe(1);
  expect(svg.animationsPaused()).toBe(false);
  delete (svg as unknown as Record<string, unknown>).setCurrentTime;
});

it('round-27 #9 twin: SMIL thaw RETENTION — unpauseAnimations throwing at thaw keeps the record; a second thaw unpauses', () => {
  const p = page();
  const { win } = p;
  const svg = p.makeSvg(4);
  p.documentSvgs.push(svg);
  win.__truongpaper_set_paused(true);
  expect(svg.animationsPaused()).toBe(true);
  // unpauseAnimations throws ONCE at the thaw (after setCurrentTime has
  // already succeeded): the record must survive the throw.
  let unpauseAttempts = 0;
  const protoUnpause = p.FakeSVGSVGElement.prototype.unpauseAnimations;
  (svg as unknown as Record<string, unknown>).unpauseAnimations = () => {
    unpauseAttempts += 1;
    if (unpauseAttempts === 1) throw new Error('unpause exploded');
    return protoUnpause.call(svg);
  };
  win.__truongpaper_set_paused(false);
  expect(svg.setTimeCalls).toEqual([4]); // seek landed before the throw
  expect(unpauseAttempts).toBe(1);
  expect(svg.unpauseCalls).toBe(0); // native unpause never ran
  expect(svg.animationsPaused()).toBe(true); // still paused — record retained
  win.__truongpaper_set_paused(true);
  win.__truongpaper_set_paused(false);
  expect(unpauseAttempts).toBe(2);
  expect(svg.setTimeCalls).toEqual([4, 4]); // second thaw re-seeks from the retained record
  expect(svg.unpauseCalls).toBe(1);
  expect(svg.animationsPaused()).toBe(false);
  delete (svg as unknown as Record<string, unknown>).unpauseAnimations;
});

it('SMIL stepper restart: a page unpauseAnimations() while UNPAUSED (rate≠1) restarts the self-terminated rate stepper', () => {
  const p = page();
  const { win } = p;
  const svg = p.makeSvg(0);
  p.documentSvgs.push(svg);
  // Rate-change path starts the stepper (an SVG must already be found).
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  // Stepper running at rate 2: each 100ms frame steps the timeline by
  // dt*(rate-1) = 0.1s.
  p.frame(0);
  p.frame(100);
  expect(svg.setTimeCalls).toHaveLength(1);
  expect(svg.setTimeCalls[0]).toBeCloseTo(0.1, 10);
  // The PAGE pauses SMIL itself (host NOT paused): the stepper filters
  // paused timelines out and self-terminates (no reschedule).
  svg.pauseAnimations();
  expect(svg.animationsPaused()).toBe(true);
  const callsAtSelfTerminate = svg.setTimeCalls.length;
  p.frame(200);
  p.frame(300);
  expect(svg.setTimeCalls).toHaveLength(callsAtSelfTerminate); // dead, no stepping
  // PAGE unpause while host-unpaused: the wrap's unconditional
  // syncSmilRateStepper() must restart the stepper — frames step again
  // (first frame only re-arms the clock baseline, second steps).
  svg.unpauseAnimations();
  expect(svg.animationsPaused()).toBe(false);
  p.frame(1000);
  expect(svg.setTimeCalls).toHaveLength(callsAtSelfTerminate); // baseline frame: no step yet
  p.frame(1100);
  expect(svg.setTimeCalls.length).toBeGreaterThan(callsAtSelfTerminate);
  expect(svg.setTimeCalls.at(-1)).toBeCloseTo(0.2, 10);
});

it('SMIL shadow-tree collection: SVGs in wired shadow roots (attachShadow-created, nested, and pre-existing) pause/resume with the document SVG', () => {
  const p = page();
  const { win } = p;
  const docSvg = p.makeSvg(1);
  p.documentSvgs.push(docSvg);
  // (a) attachShadow-created root (wired by the wrap): its FakeSvg surfaces
  // through the root's querySelectorAll('svg') collection.
  const host = new p.FakeElement();
  const shadow = host.attachShadow({ mode: 'open' });
  const shadowSvg = p.makeSvg(4);
  shadow.elements.push(shadowSvg);
  // (b) Nested root: a host inside the outer tree with its own wired root.
  const innerHost = new p.FakeElement();
  shadow.elements.push(innerHost);
  const innerShadow = innerHost.attachShadow({ mode: 'open' });
  const nestedSvg = p.makeSvg(6);
  innerShadow.elements.push(nestedSvg);
  win.__truongpaper_set_paused(true);
  for (const [label, svg] of [['document', docSvg], ['shadow', shadowSvg], ['nested', nestedSvg]] as const) {
    expect(svg.pauseCalls, label).toBe(1);
    expect(svg.animationsPaused(), label).toBe(true);
  }
  win.__truongpaper_set_paused(false);
  expect(docSvg.setTimeCalls).toEqual([1]);
  expect(shadowSvg.setTimeCalls).toEqual([4]);
  expect(nestedSvg.setTimeCalls).toEqual([6]);
  for (const [label, svg] of [['document', docSvg], ['shadow', shadowSvg], ['nested', nestedSvg]] as const) {
    expect(svg.unpauseCalls, label).toBe(1);
    expect(svg.animationsPaused(), label).toBe(false);
  }
  // (c) Pre-existing root (present before the preload evaluated, wired by
  // the install-time scan): same collection reach.
  const q = page(true, { withPreExistingShadow: true });
  const preSvg = q.makeSvg(8);
  q.preShadow!.elements.push(preSvg);
  q.win.__truongpaper_set_paused(true);
  expect(preSvg.pauseCalls).toBe(1);
  expect(preSvg.animationsPaused()).toBe(true);
  q.win.__truongpaper_set_paused(false);
  expect(preSvg.setTimeCalls).toEqual([8]);
  expect(preSvg.unpauseCalls).toBe(1);
  // (d) Round-27 #13: an SVG nested inside a <div> inside a shadow root
  // (root > div > svg) — only a real descendant querySelectorAll('svg')
  // reaches it; the old direct-children filter missed it entirely.
  const host2 = new p.FakeElement();
  const shadow2 = host2.attachShadow({ mode: 'open' });
  const div = new p.FakeElement();
  const nestedDivSvg = p.makeSvg(11);
  div.children.push(nestedDivSvg);
  shadow2.elements.push(div);
  // Fake fidelity pin: the root query itself surfaces the nested svg.
  expect(shadow2.querySelectorAll('svg')).toEqual([nestedDivSvg]);
  win.__truongpaper_set_paused(true);
  expect(nestedDivSvg.pauseCalls).toBe(1);
  expect(nestedDivSvg.animationsPaused()).toBe(true);
  win.__truongpaper_set_paused(false);
  expect(nestedDivSvg.setTimeCalls).toEqual([11]);
  expect(nestedDivSvg.unpauseCalls).toBe(1);
  expect(nestedDivSvg.animationsPaused()).toBe(false);
});

it('SMIL rate: the stepper advances setCurrentTime by dt*(rate-1) only on sub-second frames; insertion at rate joins it; rate 1 stops it', () => {
  const p = page();
  const { win, frame } = p;
  // Rate 2 with NO svg yet: no stepper can start.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  const svg = p.makeSvg(10);
  p.documentSvgs.push(svg);
  // Insertion while NOT paused at rate 2: the observer callback's
  // syncSmilRateStepper leg must start the stepper for the new SVG.
  p.mutationObservers[0].cb([{ target: p.root, addedNodes: [svg] }]);
  frame(1000); // baseline frame: records the timestamp, steps nothing
  expect(svg.setTimeCalls).toEqual([]);
  frame(1500); // dt 0.5s: +0.5*(2-1) = +0.5
  expect(svg.setTimeCalls).toEqual([10.5]);
  frame(2500); // dt 1.0s is NOT < 1: no teleport step
  expect(svg.setTimeCalls).toEqual([10.5]);
  frame(3000); // dt 0.5s again: +0.5
  expect(svg.setTimeCalls).toEqual([10.5, 11]);
  // Back to rate 1: the stepper self-terminates (no further steps).
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 1 });
  frame(3500);
  frame(4000);
  expect(svg.setTimeCalls).toEqual([10.5, 11]);
});

it('null documentElement at eval: deferred install retries via MutationObserver on document once <html> appears (exactly once)', () => {
  const p = page(true, { nullDocumentElement: true, withPreExistingIframe: true });
  // Deferred: ONLY the retry observer exists (on document, childList);
  // the main observer is not installed and the pre-existing iframe is
  // NOT synced yet.
  expect(p.mutationObservers).toHaveLength(1);
  expect(p.mutationObservers[0].observe).toHaveBeenCalledWith(p.document, { childList: true });
  expect(p.preIframe!.state!.paused).toBeUndefined();
  const retry = p.mutationObservers[0];
  // The parser inserts <html>; the retry observer fires.
  (p.document as { documentElement: unknown }).documentElement = p.root;
  retry.cb([]);
  expect(retry.disconnect).toHaveBeenCalledTimes(1);
  expect(p.mutationObservers).toHaveLength(2);
  expect(p.mutationObservers[1].observe).toHaveBeenCalledWith(p.root, { childList: true, subtree: true });
  // Install ran its initial scans: the pre-existing iframe is synced.
  expect(p.preIframe!.state!.paused).toBe(false);
  expect(p.preIframe!.loadHandlerCount()).toBe(1);
});

it('null documentElement at eval: DOMContentLoaded backstop installs when the root exists by then; firing it while still null installs nothing', () => {
  // Page B: root appears BEFORE DOMContentLoaded — the backstop installs.
  const p = page(true, { nullDocumentElement: true });
  expect(p.mutationObservers).toHaveLength(1);
  const retryB = p.mutationObservers[0];
  (p.document as { documentElement: unknown }).documentElement = p.root;
  p.fire('DOMContentLoaded', p.document);
  expect(retryB.disconnect).toHaveBeenCalledTimes(1);
  expect(p.mutationObservers).toHaveLength(2);
  expect(p.mutationObservers[1].observe).toHaveBeenCalledWith(p.root, { childList: true, subtree: true });
  // Page A: DOMContentLoaded fires while documentElement is STILL null —
  // the retry must not install (and must not disconnect the retry
  // observer: the mutation path can still succeed when <html> appears).
  const q = page(true, { nullDocumentElement: true });
  const retryA = q.mutationObservers[0];
  q.fire('DOMContentLoaded', q.document);
  expect(q.mutationObservers).toHaveLength(1);
  expect(retryA.disconnect).not.toHaveBeenCalled();
});

it('round-29 #14: deferred install is exactly-once ACROSS triggers — MO-then-DCL and DCL-then-MO each install one observer', () => {
  // MO first, then the DOMContentLoaded backstop fires anyway: the
  // install guard must make the second trigger a no-op (a missing guard
  // installs a second main observer on the same root).
  const p = page(true, { nullDocumentElement: true });
  const retryP = p.mutationObservers[0];
  (p.document as { documentElement: unknown }).documentElement = p.root;
  retryP.cb([]);
  expect(p.mutationObservers).toHaveLength(2);
  expect(retryP.disconnect).toHaveBeenCalledTimes(1);
  p.fire('DOMContentLoaded', p.document);
  expect(p.mutationObservers).toHaveLength(2); // still ONE main observer
  expect(p.mutationObservers[1].observe).toHaveBeenCalledTimes(1);
  expect(p.mutationObservers[1].observe).toHaveBeenCalledWith(p.root, { childList: true, subtree: true });
  // DCL first, then the (disconnected) retry observer's callback fires:
  // same exactly-once outcome in the other order.
  const q = page(true, { nullDocumentElement: true });
  const retryQ = q.mutationObservers[0];
  (q.document as { documentElement: unknown }).documentElement = q.root;
  q.fire('DOMContentLoaded', q.document);
  expect(q.mutationObservers).toHaveLength(2);
  expect(retryQ.disconnect).toHaveBeenCalledTimes(1);
  retryQ.cb([]);
  expect(q.mutationObservers).toHaveLength(2);
  expect(q.mutationObservers[1].observe).toHaveBeenCalledTimes(1);
  expect(retryQ.disconnect).toHaveBeenCalledTimes(1); // not re-disconnected by the dead trigger
});

it('cancels the native frame handle when a frame is cancelled during playback', () => {
  const p = page();
  const { win, frame, nativeRequest, nativeCancel } = p;
  // Consume native handle 1 directly so preload id 1 maps to native handle 2:
  // the assertion below then proves the preload translates ids through its
  // map instead of cancelling its own id natively.
  nativeRequest(() => {});
  const draw = vi.fn();
  const id = win.requestAnimationFrame(draw);
  // Capture the stale NATIVE callback before cancelling: a browser can
  // still deliver a callback whose handle was just cancelled (queued
  // task), and the schedule guard must drop it because the frame id is
  // gone from the preload's map — not merely because pending was cleared.
  const staleNativeCb = [...p.pendingFrames.values()].at(-1) as (time: number) => void;
  expect(typeof staleNativeCb).toBe('function');
  win.cancelAnimationFrame(id);
  expect(nativeCancel).toHaveBeenCalledExactlyOnceWith(2);
  staleNativeCb(100); // stale delivery after cancelAnimationFrame
  expect(draw).not.toHaveBeenCalled();
  frame(100);
  expect(draw).not.toHaveBeenCalled();
  // Cancelling again is a no-op (the frame is gone from the preload's map).
  win.cancelAnimationFrame(id);
  expect(nativeCancel).toHaveBeenCalledTimes(1);
});

it('suppresses play() while paused and plays it for real on resume', async () => {
  const { win, idle } = page();
  win.__truongpaper_set_paused(true);
  await idle.play();
  expect(idle.paused).toBe(true); // suppressed: native play never ran
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // the deferred play is honoured on resume
});

it("an element's own pause() after a suppressed play removes it from the resume set", async () => {
  const { win, idle, playing } = page();
  win.__truongpaper_set_paused(true);
  // Both plays are suppressed (deferred onto playingMedia) while paused.
  await idle.play();
  await playing.play();
  expect(idle.paused).toBe(true); // suppressed: native play never ran
  expect(playing.paused).toBe(true);
  // The element itself pauses (its own pause() wrapper): that withdrawal
  // must remove it from the deferred-resume set.
  idle.pause();
  win.__truongpaper_set_paused(false);
  // Resume replays the still-deferred element but NOT the withdrawn one.
  expect(playing.paused).toBe(false);
  expect(idle.paused).toBe(true);
});

it('round-28 #5: a pause EVENT does not clear a host-paused deferred intent (contrast the own-pause() wrapper leg above)', async () => {
  const { win, idle, playing } = page();
  win.__truongpaper_set_paused(true);
  // Both plays suppressed (deferred onto playingMedia) while paused.
  await idle.play();
  await playing.play();
  expect(idle.paused).toBe(true); // suppressed: native play never ran
  expect(playing.paused).toBe(true);
  // The page fires a bare pause EVENT at idle (no pause() call, so the
  // preload's page-pause WRAPPER — which legitimately clears intent,
  // see the leg above — never runs). The preload's own pause-event
  // listener (activeMedia drop only) must NOT clear the deferred play:
  // the host's pauseMedia fires exactly this event right after
  // recording intent (now realistic in the fake). Control: a second
  // event on the control at thaw proves the thaw path below is live.
  idle.dispatchEvent(new Event('pause'));
  expect(idle.paused).toBe(true);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // still resumes at thaw despite the pause event
  expect(playing.paused).toBe(false); // control replayed
});

it('round-27 #10: a NON-document element\'s own pause() drops it from activeMedia (volume pin — the document sweep cannot reach it)', async () => {
  const p = page();
  const { win, playing } = p;
  // Never-connected pool voice: NOT in the document query (the harness
  // document returns only the playing/idle fixtures), NOT in rootChildren.
  // The ONLY sweep that can reach it is activeMedia (via trackMedia on
  // play) — so volume + pause behavior below pins activeMedia membership,
  // which the document-reachable idle fixture above cannot isolate.
  const outsider = new p.Media();
  outsider.tagName = 'AUDIO';
  outsider.isConnected = false;
  expect(p.document.querySelectorAll('audio')).not.toContain(outsider);
  await outsider.play(); // real play → trackMedia → activeMedia
  expect(outsider.paused).toBe(false);
  // Volume pin (baseline): the set_volume sweep reaches outsider ONLY via
  // activeMedia — its native level follows the master level.
  win.__truongpaper_set_volume(0.5);
  expect(outsider.outputLevel()).toBeCloseTo(0.5);
  expect(playing.outputLevel()).toBeCloseTo(0.5); // document control
  // Host pause freezes it via the activeMedia leg (document sweep misses
  // it) and records its deferred play…
  win.__truongpaper_set_paused(true);
  expect(outsider.paused).toBe(true);
  // …then its OWN pause() wrapper withdraws both the deferred play AND
  // activeMedia membership (clearDeferredPlay's paused-drop).
  outsider.pause();
  win.__truongpaper_set_paused(false);
  expect(outsider.paused).toBe(true); // NOT replayed at thaw
  // Volume pin (the assertion): a later volume sweep must NOT reach
  // outsider (dropped from activeMedia; document query never had it),
  // while the document control still syncs. Deleting the activeMedia
  // drop in clearDeferredPlay would sync outsider to 0.25 here.
  win.__truongpaper_set_volume(0.25);
  expect(outsider.outputLevel()).toBeCloseTo(0.5); // unchanged: not in activeMedia
  expect(playing.outputLevel()).toBeCloseTo(0.25); // control still swept
});

it('load() while paused discards the deferred play (resource reset)', async () => {
  const { win, idle, playing } = page();
  win.__truongpaper_set_paused(true);
  // Both plays suppressed/deferred while paused (control: playing).
  await idle.play();
  await playing.play();
  expect(idle.paused).toBe(true);
  // load() resets the resource: the preload's load wrapper discards
  // idle's deferred play for the OLD resource. The mock's native load
  // empties ASYNCHRONOUSLY (queued microtask), and there is NO await
  // between load() and the resume below — so at resume time the emptied
  // listener cannot have run yet: only the synchronous wrapper discard
  // can explain idle staying paused. (The listener's own discard path is
  // pinned separately by the dispatched-emptied tests.)
  idle.load();
  expect(idle.paused).toBe(true);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Let the queued emptied land late: it must not resurrect anything.
  await Promise.resolve();
  await Promise.resolve();
  expect(idle.paused).toBe(true);
  expect(playing.paused).toBe(false);
});

it('assigning src while paused discards the deferred play and stores the new src', async () => {
  const { win, idle, playing } = page();
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  // The src setter wrapper clears the deferred play synchronously with
  // the assignment, then the native setter stores the new value.
  idle.src = 'replacement.mp4';
  expect(idle.src).toBe('replacement.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
});

it('assigning srcObject while paused discards the deferred play and stores the new srcObject', async () => {
  const { win, idle, playing } = page();
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  // The srcObject setter wrapper (the src twin through the other
  // reflecting property) clears the deferred play synchronously, then
  // the native setter stores the new value.
  const stream = { id: 'replacement-stream' };
  idle.srcObject = stream;
  expect(idle.srcObject).toBe(stream);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
});

it('setAttribute/removeAttribute src resets while paused discard the deferred play; unrelated attributes do not', async () => {
  const { win, idle, playing } = page();
  // Leg 1 — setAttribute('src'): the attribute path bypasses the IDL
  // setter, so only the prototype interception can discard. Uppercase
  // 'SRC' folds to the same reset (preload lowercases the name).
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  idle.setAttribute('SRC', 'replacement.mp4');
  expect(idle.src).toBe('replacement.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg 2 — setAttribute('poster') is NOT a resource reset: the deferred
  // play survives and replays at thaw.
  win.__truongpaper_set_paused(true);
  await idle.play();
  idle.setAttribute('poster', 'poster.png');
  expect(idle.getAttribute('poster')).toBe('poster.png');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // replayed: poster is not a reset
  // Leg 3 — removeAttribute('src') discards like setAttribute does.
  win.__truongpaper_set_paused(true);
  await idle.play();
  idle.removeAttribute('src');
  expect(idle.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  // Leg 4 — setAttribute('srcobject', …) is the OTHER reflecting reset:
  // the attribute path discards the deferred play too (mock stores it as
  // an attribute; the IDL srcObject is untouched, as in a browser).
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  idle.setAttribute('srcObject', 'replacement-stream');
  expect(idle.getAttribute('srcobject')).toBe('replacement-stream');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg 5 — removeAttribute('srcObject') discards likewise.
  win.__truongpaper_set_paused(true);
  await idle.play();
  idle.removeAttribute('SRCObject');
  expect(idle.getAttribute('srcobject')).toBeNull();
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
});

it('setAttributeNode/removeAttributeNode src resets while paused discard the deferred play; unrelated attr nodes do not', async () => {
  const { win, idle, playing } = page();
  // Leg 1 — setAttributeNode(src): node form of the attribute reset,
  // intercepted on the media prototype (bypasses the IDL setter).
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  const srcNode = { name: 'SRC', value: 'node-replacement.mp4' };
  idle.setAttributeNode(srcNode);
  expect(idle.src).toBe('node-replacement.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg 2 — an unrelated attr node (poster) is not a resource reset.
  win.__truongpaper_set_paused(true);
  await idle.play();
  idle.setAttributeNode({ name: 'poster', value: 'poster.png' });
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // replayed
  // Leg 3 — removeAttributeNode(src) discards like set does. Removes the
  // SAME node object leg 1 attached (a fresh {name:'src'} literal would
  // be a detached removal and throw in a real DOM — see the strictness
  // pin below; the old permissive fake accepted that impossible sequence).
  win.__truongpaper_set_paused(true);
  await idle.play();
  idle.removeAttributeNode(srcNode);
  expect(idle.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  // Leg 4 — setAttributeNode(srcobject) discards through the same wrap.
  win.__truongpaper_set_paused(true);
  await idle.play();
  idle.setAttributeNode({ name: 'srcObject', value: 'stream-node' });
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
});

it('Attr node fakes throw for REUSED and DETACHED nodes (real DOM attachment semantics)', async () => {
  const p = page();
  const { idle, playing } = p;
  const owned = { name: 'src', value: 'a.mp4' };
  idle.setAttributeNode(owned);
  expect((owned as { ownerElement?: unknown }).ownerElement).toBe(idle);
  // REUSED: an Attr already owned by idle cannot be set on playing.
  expect(() => playing.setAttributeNode(owned)).toThrow(/already in use/);
  expect(playing.src).toBe('');
  const fakeAttr = new p.FakeAttr('src', 'b.mp4');
  fakeAttr.ownerElement = idle;
  expect(() => playing.setAttributeNode(fakeAttr)).toThrow(/already in use/);
  // DETACHED removal: a never-attached node, and a node owned elsewhere.
  expect(() => idle.removeAttributeNode({ name: 'src', value: 'x.mp4' })).toThrow(/not associated/);
  expect(() => playing.removeAttributeNode(owned)).toThrow(/not associated/);
  // Same-node removal works, clears ownership, and reflects into src.
  expect(idle.removeAttributeNode(owned)).toBe(owned);
  expect((owned as { ownerElement?: unknown }).ownerElement).toBeNull();
  expect(idle.src).toBe('');
  // setAttributeNode RETURNS the replaced Attr node (identity): a first
  // attach returns null; replacing that node returns IT (ownerless now),
  // and the new node owns the attribute.
  expect(idle.setAttributeNode(owned)).toBeNull();
  const replacement = { name: 'src', value: 'z.mp4' };
  expect(idle.setAttributeNode(replacement)).toBe(owned);
  expect((owned as { ownerElement?: unknown }).ownerElement).toBeNull();
  expect((replacement as { ownerElement?: unknown }).ownerElement).toBe(idle);
  expect(idle.src).toBe('z.mp4');
  // A name with nothing attached returns null (no synthesized copy).
  expect(playing.setAttributeNode({ name: 'poster', value: 'p.png' })).toBeNull();
  // <source> node forms enforce the same attachment rules.
  const source = new p.FakeSourceElement();
  source.parentNode = idle;
  const sourceNode = { name: 'src', value: 's.mp4' };
  source.setAttributeNode(sourceNode);
  expect(() => idle.setAttributeNode(sourceNode)).toThrow(/already in use/);
  expect(() => source.removeAttributeNode({ name: 'src', value: 'other.mp4' })).toThrow(/not associated/);
  expect(source.removeAttributeNode(sourceNode)).toBe(sourceNode);
  // String-form setAttribute UPDATES the previously attached Attr node
  // IN PLACE (real DOM, round-24 #98 fake-fidelity fix — this pin used
  // to assert the fake's wrong detach): the same node stays associated
  // with the new value, and removeAttributeNode(old) SUCCEEDS after the
  // string set (a browser does exactly this).
  const source2 = new p.FakeSourceElement();
  source2.parentNode = idle;
  const replacedNode = { name: 'src', value: 'one.mp4' };
  source2.setAttributeNode(replacedNode);
  expect((replacedNode as { ownerElement?: unknown }).ownerElement).toBe(source2);
  source2.setAttribute('src', 'two.mp4');
  expect((replacedNode as { ownerElement?: unknown }).ownerElement).toBe(source2); // identity retained
  expect(replacedNode.value).toBe('two.mp4'); // updated in place
  expect(source2.src).toBe('two.mp4');
  expect(source2.getAttribute('src')).toBe('two.mp4');
  expect(source2.removeAttributeNode(replacedNode)).toBe(replacedNode); // MUST succeed
  expect((replacedNode as { ownerElement?: unknown }).ownerElement).toBeNull();
  expect(source2.src).toBe('');
});

it('paused Attr-THROW legs: a throwing setAttributeNode clears only the TARGET element deferred play (production clears before the native call), while a throwing removeAttributeNode clears NOTHING (round-50 presence-probe + clear-after-native-success)', async () => {
  const p = page();
  const { win, idle, playing } = p;
  // Leg 1 — removeAttributeNode THROWS for a detached node: the round-50
  // wrap probes presence, calls native FIRST (throws /not associated/),
  // and only then would reset — so the throw propagates before any
  // clear and idle's deferred play SURVIVES to replay at thaw (the old
  // unconditional pre-native clear discarded it for a no-op removal).
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  expect(() => idle.removeAttributeNode({ name: 'src', value: 'detached.mp4' })).toThrow(/not associated/);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // SURVIVED: native threw before the clear
  expect(playing.paused).toBe(false); // control replayed
  // Leg 1b — a SUCCESSFUL removal of an ATTACHED src node still resets:
  // presence probe hits, native succeeds, clear lands after it.
  const attachedSrc = { name: 'src', value: 'attached-remove.mp4' };
  idle.setAttributeNode(attachedSrc);
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  expect(idle.removeAttributeNode(attachedSrc)).toBe(attachedSrc);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed: attached removal reset the intent
  expect(playing.paused).toBe(false); // control replayed
  // Leg 2 — the throwing op targets the OTHER element: playing tries to
  // setAttributeNode a node already owned by idle (/already in use/). The
  // wrap clears only `this` (playing) deferred intent; idle's deferred
  // play SURVIVES the throw on another element and replays at thaw.
  // Attach the node BEFORE pausing: a successful src setAttributeNode on
  // idle while paused would itself legitimately clear idle's deferred
  // play (the leg-1 resource reset), masking the throw-on-other-element
  // survival being pinned here.
  const ownedByIdle = { name: 'src', value: 'owned.mp4' };
  idle.setAttributeNode(ownedByIdle);
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  expect(() => playing.setAttributeNode(ownedByIdle)).toThrow(/already in use/);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // SURVIVED: the throw was on playing, not idle
  expect(playing.paused).toBe(true); // playing's own deferred intent was cleared pre-native
});

it('Attr value writes and <source> src swaps while paused discard the deferred play (Attr/HTMLSourceElement wraps)', async () => {
  const p = page();
  const { win, idle, playing } = p;
  // Leg 1 — an ATTACHED Attr node's value write: the Attr.prototype value
  // trap resolves ownerElement (a media element) + name src → discard.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  const srcAttr = new p.FakeAttr('src', 'old.mp4');
  srcAttr.ownerElement = idle;
  srcAttr.value = 'attr-replacement.mp4';
  expect(srcAttr.value).toBe('attr-replacement.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg 1b (round-23 #98) — owner reflection via REAL attach: a FakeAttr
  // attached through setAttributeNode gets ownerElement=<idle> from the
  // attach itself (legs above assign it by hand, which no browser
  // sequence produces); its later value write discards like Leg 1.
  const attachedAttr = new p.FakeAttr('src', 'attached.mp4');
  expect(attachedAttr.ownerElement).toBeNull();
  idle.setAttributeNode(attachedAttr);
  expect(attachedAttr.ownerElement).toBe(idle);
  expect(idle.src).toBe('attached.mp4');
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  attachedAttr.value = 'attached-replacement.mp4';
  expect(attachedAttr.value).toBe('attached-replacement.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg 2 — an attached poster Attr value write does NOT discard.
  win.__truongpaper_set_paused(true);
  await idle.play();
  const posterAttr = new p.FakeAttr('poster', 'old.png');
  posterAttr.ownerElement = idle;
  posterAttr.value = 'new.png';
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // replayed
  // Leg 2b — a srcobject Attr VALUE write on a media owner discards (the
  // OTHER reflecting attribute, via the Attr.prototype trap).
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  const srcObjectAttr = new p.FakeAttr('srcObject', 'old-stream');
  srcObjectAttr.ownerElement = idle;
  srcObjectAttr.value = 'new-stream';
  expect(srcObjectAttr.value).toBe('new-stream');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg 2c — a DETACHED src Attr (ownerElement null) value write does NOT
  // discard: no owner media element resolves, so no reset is routed.
  win.__truongpaper_set_paused(true);
  await idle.play();
  const detachedAttr = new p.FakeAttr('src', 'detached-old.mp4');
  detachedAttr.value = 'detached-new.mp4';
  expect(detachedAttr.value).toBe('detached-new.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // replayed
  // Leg 2d — a <source>-owned srcobject Attr resets its PARENT media.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  const sourceForAttr = new p.FakeSourceElement();
  sourceForAttr.parentNode = idle;
  const sourceObjectAttr = new p.FakeAttr('srcobject', 'source-old-stream');
  sourceObjectAttr.ownerElement = sourceForAttr;
  sourceObjectAttr.value = 'source-new-stream';
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg 2e (round-23 #98) — <source> owner reflection via attach, and
  // DETACH clears it: attached via setAttributeNode the value write
  // discards the parent's deferred play; after removeAttributeNode
  // (ownerElement back to null) a value write discards nothing.
  const attachedSourceAttr = new p.FakeAttr('src', 'source-attached.mp4');
  expect(attachedSourceAttr.ownerElement).toBeNull();
  sourceForAttr.setAttributeNode(attachedSourceAttr);
  expect(attachedSourceAttr.ownerElement).toBe(sourceForAttr);
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  attachedSourceAttr.value = 'source-attached-new.mp4';
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  sourceForAttr.removeAttributeNode(attachedSourceAttr);
  expect(attachedSourceAttr.ownerElement).toBeNull();
  win.__truongpaper_set_paused(true);
  await idle.play();
  attachedSourceAttr.value = 'source-detached-new.mp4';
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // replayed: detached write routes nowhere
  // Leg 3 — a <source> child's src IDL swap resets its parent media.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  const source = new p.FakeSourceElement();
  source.parentNode = idle;
  source.src = 'source-replacement.mp4';
  expect(source.src).toBe('source-replacement.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg 4 — setAttribute('src') on the <source> element itself (bypassing
  // both the IDL trap and the media-prototype wraps) discards via the
  // source-prototype attribute wrap.
  win.__truongpaper_set_paused(true);
  await idle.play();
  source.setAttribute('src', 'source-attr-replacement.mp4');
  expect(source.src).toBe('source-attr-replacement.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  // Leg 5 — removeAttribute('src') on the source discards likewise.
  win.__truongpaper_set_paused(true);
  await idle.play();
  source.removeAttribute('src');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  // Leg 6 — OBSERVER source-child reset: a source node added under the
  // media element (record.target) discards the deferred play.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  p.mutationObservers[0].cb([{ target: idle, addedNodes: [source], removedNodes: [] }]);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg 7 — observer REMOVAL of a source child resets the same way.
  win.__truongpaper_set_paused(true);
  await idle.play();
  p.mutationObservers[0].cb([{ target: idle, addedNodes: [], removedNodes: [source] }]);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  // Leg 8 — <source> setAttributeNode('src') discards via the
  // source-prototype NODE-form wrap (bypasses IDL + string forms).
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  const sourceSrcNode = { name: 'src', value: 'source-node.mp4' };
  source.setAttributeNode(sourceSrcNode);
  expect(source.src).toBe('source-node.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg 9 — <source> removeAttributeNode(same node) discards likewise.
  win.__truongpaper_set_paused(true);
  await idle.play();
  source.removeAttributeNode(sourceSrcNode);
  expect(source.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  // Leg 10 — a poster node-form on the source is NOT a resource reset.
  win.__truongpaper_set_paused(true);
  await idle.play();
  source.setAttributeNode({ name: 'poster', value: 'poster.png' });
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // replayed
});

it('round-31 #21: observer-episode legs — pure source append + post-detection play survives the paired emptied; handled-sync-then-observer-swap discards the post-sync intent', async () => {
  const p = page();
  const { win, idle, playing } = p;
  // Leg A — PURE source append (observer-detected, no preceding sync
  // reset in this toggle period): the detection schedules a clear keyed
  // on the intent generation AT DETECTION; a play() recorded AFTER the
  // detection bumps the generation and must survive — including against
  // the paired `emptied` for the same swap (same handled episode).
  const appended = new p.FakeSourceElement();
  appended.parentNode = idle;
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  p.mutationObservers[0].cb([{ target: idle, addedNodes: [appended], removedNodes: [] }]);
  await idle.play(); // post-detection intent (generation advances past the detection key)
  idle.dispatchEvent(new Event('emptied')); // paired leg of the same episode: deduped
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // SURVIVED: post-detection play replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg B — HANDLED-SYNC-then-observer-swap: a sync src swap opens an
  // episode; its `emptied` leg lands first (handled, sparing the
  // post-sync play recorded after it). A LATER pure observer append is
  // then an INDEPENDENT reset (not another leg of the sync swap): it
  // must discard the post-sync intent instead of deduping against the
  // handled sync episode and letting the swapped source replay.
  const swapped = new p.FakeSourceElement();
  swapped.parentNode = idle;
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  idle.src = 'sync-swap.mp4'; // synchronous reset: clears intent, opens the episode
  await idle.play(); // post-sync intent for the NEW resource
  idle.dispatchEvent(new Event('emptied')); // first async leg of the sync episode: handled, spares post-sync intent
  p.mutationObservers[0].cb([{ target: idle, addedNodes: [swapped], removedNodes: [] }]); // independent observer swap
  win.__truongpaper_set_paused(false); // same-task thaw flushes the observer leg's clear
  expect(idle.paused).toBe(true); // NOT replayed: observer swap discarded the post-sync intent
  expect(playing.paused).toBe(false); // control replayed
});

it('round-32 #39: UNPAUSED observer episode — a reinsert+source-swap in the SAME batch does not replay the swapped element', async () => {
  const p = page();
  const { win, playing } = p;
  const observer = p.mutationObservers[0];
  const fireRecords = (records: unknown[]) => observer.cb(records as never);
  // Park the element detached-resume style, then thaw while detached so
  // the reinsertion below happens while UNPAUSED (native playback would
  // restart inside reattach if the swap leg did not land first).
  await playing.play();
  expect(playing.paused).toBe(false);
  win.__truongpaper_set_paused(true);
  expect(playing.paused).toBe(true); // host pause recorded the intent
  playing.isConnected = false;
  fireRecords([{ target: p.root, removedNodes: [playing], addedNodes: [] }]);
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(true); // park kept through thaw (ghost not played)
  // SAME batch: the reinsert record FIRST, the <source>-swap record
  // SECOND. The <source> reset legs are scheduled before any
  // prune/reattach leg of the batch, so the reattach's flush lands the
  // clear (withdrawing the park) BEFORE it could play the swapped
  // resource natively. Sequential processing would reattach+play on the
  // first record and only then clear the (already-playing) intent.
  const swappedSource = new p.FakeSourceElement();
  swappedSource.parentNode = playing;
  playing.isConnected = true;
  fireRecords([
    { target: p.root, addedNodes: [playing], removedNodes: [] },
    { target: playing, addedNodes: [swappedSource], removedNodes: [] },
  ]);
  expect(playing.paused).toBe(true); // NOT replayed: same-batch swap withdrew the park first
  // Control: the identical park flow with a reinsert-ONLY batch (no swap
  // in it) DOES resume on reinsertion while unpaused — so the leg above
  // is the swap's doing, not a broken reinsert path.
  await playing.play();
  expect(playing.paused).toBe(false);
  win.__truongpaper_set_paused(true);
  expect(playing.paused).toBe(true);
  playing.isConnected = false;
  fireRecords([{ target: p.root, removedNodes: [playing], addedNodes: [] }]);
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(true);
  playing.isConnected = true;
  fireRecords([{ target: p.root, addedNodes: [playing], removedNodes: [] }]);
  expect(playing.paused).toBe(false); // replayed: no swap intervened
});

it('a dispatched emptied after a DEFERRED (suppressed) play discards that deferred play', async () => {
  const { win, idle, playing } = page();
  win.__truongpaper_set_paused(true);
  // Neither element ever really played: both plays are SUPPRESSED while
  // paused and deferred. The suppressed branch trackMedia()s the element
  // first — that wiring is what lets a later emptied discard the deferred
  // intent (an element only tracked via a real play would miss this).
  await idle.play();
  await playing.play();
  expect(idle.paused).toBe(true);
  expect(playing.paused).toBe(true);
  idle.dispatchEvent(new Event('emptied'));
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
});

it('a dispatched emptied while paused discards the deferred play for a tracked element', async () => {
  const { win, idle, playing } = page();
  // Tracked + running, then host-paused (both deferred for resume).
  await idle.play();
  await playing.play();
  win.__truongpaper_set_paused(true);
  expect(idle.paused).toBe(true);
  expect(playing.paused).toBe(true);
  // The resource empties (what a native load()/src change fires): the
  // trackMedia emptied listener drops idle from the deferred set.
  idle.dispatchEvent(new Event('emptied'));
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
});

it('round-27 #8: same-task src-swap → play() → stale emptied spares the post-reset intent (stale budget)', async () => {
  const { win, idle, playing } = page();
  win.__truongpaper_set_paused(true);
  await idle.play(); // deferred intent for the OLD resource
  await playing.play(); // control
  // Same-task sequence, no thaw in between: swap the resource (the sync
  // reset leg clears the old intent AND stamps a one-shot stale budget),
  // then record a NEW deferred play for the new resource (gen bump), then
  // deliver the STALE emptied belonging to the pre-swap resource.
  idle.src = 'replacement.mp4';
  expect(idle.src).toBe('replacement.mp4');
  await idle.play(); // deferred intent recorded AFTER the reset
  expect(idle.paused).toBe(true); // suppressed while paused
  idle.dispatchEvent(new Event('emptied')); // stale for the old resource — must consume the budget, spare the new intent
  win.__truongpaper_set_paused(false);
  // The stale-budget spare: the new resource's play replays at thaw. (If
  // the emptied simply scheduled an unconditional clear, the thaw's
  // synchronous flush would clear the post-reset intent and idle would
  // stay paused here.)
  expect(idle.paused).toBe(false);
  expect(playing.paused).toBe(false); // control replayed
});

it('round-27 #8 twin: emptied microtask clear spares a play() recorded after the emptied leg (gen recheck, no sync-thaw flush)', async () => {
  const { win, idle, playing } = page();
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  // Emptied with NO stale budget (no preceding sync reset): the clear is
  // deferred to a microtask keyed on the intent generation at detection.
  idle.dispatchEvent(new Event('emptied'));
  // A play() recorded AFTER the emptied leg bumps the generation…
  await idle.play();
  // …and the microtask is allowed to RUN before any thaw (deliberately
  // NOT thawing synchronously, which would flush-rescue via the thaw
  // path and mask a missing/broken microtask clear): the gen recheck in
  // the microtask itself must spare the newer intent.
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
  expect(idle.paused).toBe(true); // still suppressed (host paused), intent intact
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // replayed: post-emptied play survived the microtask clear
  expect(playing.paused).toBe(false); // control replayed
});

it('round-27 #8 control: an emptied microtask clear with NO intervening play() discards the deferred intent', async () => {
  const { win, idle, playing } = page();
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  idle.dispatchEvent(new Event('emptied'));
  // Let the microtask clear RUN (no play() after the leg, no sync thaw):
  // the intent is discarded by the microtask path itself.
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed — cleared by the microtask, not by thaw flush
  expect(playing.paused).toBe(false); // control replayed
});

it('freezes media and animations that start natively while paused, sparing the reveal', () => {
  const { win, fire, idle, animation, reveal } = page();
  win.__truongpaper_set_paused(true);
  // A media element starts on its own (autoplay / native play bypassing the
  // overridden play()) while paused: the captured 'play' handler re-pauses it.
  idle.paused = false;
  fire('play', idle);
  expect(idle.paused).toBe(true);
  // Animations started while paused are frozen by both event kinds...
  animation.playState = 'running';
  fire('animationstart', idle);
  expect(animation.playState).toBe('paused');
  animation.playState = 'running';
  fire('transitionrun', idle);
  expect(animation.playState).toBe('paused');
  // ...but the host's reveal animation is exempt and keeps running.
  expect(reveal.playState).toBe('running');
  // Playback-rate sync: the tracked media and normal animations take the new
  // rate (via the prototype playbackRate setter); the reveal keeps its own.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(idle.playbackRate).toBe(2);
  expect(animation.playbackRate).toBe(2);
  expect(reveal.playbackRate).toBe(1);
  win.__truongpaper_set_paused(false);
  expect(reveal.playState).toBe('running');
});

it('animations the PAGE paused itself are not resurrected by a host pause/resume cycle (only host-paused ones replay)', () => {
  const { win, animation } = page();
  // Control phase: animation RUNNING at host pause → host pauses it (tracked)
  // → host resume replays it. Proves the resume replay path is live.
  win.__truongpaper_set_paused(true);
  expect(animation.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  expect(animation.playState).toBe('running');
  // The page pauses its OWN animation while the host is running (its own
  // pause() — playState flipped outside any host pause). The host pause
  // sweep must skip it (not running → not tracked), so the following host
  // resume must NOT resurrect it: replaying every collected animation
  // would override the page's own pause.
  animation.pause();
  expect(animation.playState).toBe('paused');
  win.__truongpaper_set_paused(true);
  expect(animation.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  expect(animation.playState).toBe('paused'); // not resurrected
  // And once the page runs it again on its own, a fresh host cycle tracks
  // and replays it normally (no permanent blacklist from the page pause).
  animation.play();
  win.__truongpaper_set_paused(true);
  expect(animation.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  expect(animation.playState).toBe('running');
});

it('a pause the PAGE issues DURING the host pause is not overridden at resume (page-pause isolation from the host-paused set)', () => {
  const { win, animation } = page();
  // Host pause freezes the running animation and tracks it for replay.
  win.__truongpaper_set_paused(true);
  expect(animation.playState).toBe('paused');
  // DURING the host pause the page drives its own animation lifecycle: it
  // starts the animation again, then pauses it for its own reasons (e.g. a
  // visibilitychange handler inside the wallpaper). That later, explicit
  // page pause must be isolated from the host's replay set — the same
  // "never override the page's own pause" rule the pre-pause pin above
  // establishes, applied to pauses issued while the host pause is active.
  animation.play();
  expect(animation.playState).toBe('running');
  animation.pause();
  expect(animation.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  expect(animation.playState).toBe('paused'); // NOT resurrected by the host resume
});

it('page-pause isolation for a PROTOTYPE-pause animation (no own pause until the host wraps it; thaw restores via the delete path)', () => {
  const p = page(true, { withPreExistingShadow: true });
  const { win } = p;
  // A FakeAnimation's pause/play live on the CLASS prototype — the
  // instance has no own `pause` (unlike the object-literal animation in
  // the pin above). The host wrap must still install its interceptor as
  // an OWN property while paused, and unwrap must DELETE it at thaw so
  // the prototype method shows through again.
  const fake = new p.FakeAnimation(undefined, undefined, { id: 'proto-anim' });
  expect(Object.hasOwn(fake, 'pause')).toBe(false);
  expect(fake.pause).toBe(p.FakeAnimation.prototype.pause);
  p.preShadow!.animations.push(fake);
  // Host pause sweep (collectAnimations reaches the shadow root): wraps,
  // pauses and tracks the prototype-pause animation.
  win.__truongpaper_set_paused(true);
  expect(fake.playState).toBe('paused');
  expect(Object.hasOwn(fake, 'pause')).toBe(true); // interceptor installed
  expect(fake.pause).not.toBe(p.FakeAnimation.prototype.pause);
  // Page drives its own lifecycle DURING the host pause, through the
  // (wrapped) pause: the thaw must not resurrect this page pause.
  // (The Animation.prototype play wrapper is now live in this harness:
  // the direct play() start is immediately host-re-paused — the page
  // pause() below is what removes it from the resume set for good.)
  fake.play();
  expect(fake.playState).toBe('paused');
  fake.pause();
  expect(fake.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  expect(fake.playState).toBe('paused'); // NOT resurrected
  // Delete path: the own wrapper is gone, prototype pause visible again.
  expect(Object.hasOwn(fake, 'pause')).toBe(false);
  expect(fake.pause).toBe(p.FakeAnimation.prototype.pause);
  // Control cycle: the same prototype-pause animation, host-paused with
  // NO page pause in between, IS replayed at thaw (replay path live for
  // prototype-pause animations too) and again unwraps via delete.
  fake.play();
  win.__truongpaper_set_paused(true);
  expect(fake.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  expect(fake.playState).toBe('running');
  expect(Object.hasOwn(fake, 'pause')).toBe(false);
});

it('round-27 #11: a page-REPLACED own pause during host pause survives the thaw intact', () => {
  const p = page(true, { withPreExistingShadow: true });
  const { win } = p;
  const fake = new p.FakeAnimation(undefined, undefined, { id: 'replace-own-pause-anim' });
  p.preShadow!.animations.push(fake);
  const control = new p.FakeAnimation(undefined, undefined, { id: 'replace-own-pause-control' });
  p.preShadow!.animations.push(control);
  win.__truongpaper_set_paused(true);
  expect(fake.playState).toBe('paused');
  expect(Object.hasOwn(fake, 'pause')).toBe(true); // host wrapper installed
  const hostWrapper = fake.pause;
  // Page pause through the wrapper first (removes it from the replay set),
  // then the page REPLACES its own pause with a custom implementation.
  fake.pause();
  expect(fake.playState).toBe('paused');
  let pagePauseCalls = 0;
  const pageReplacement = function (this: { playState: string }) {
    pagePauseCalls += 1;
    this.playState = 'paused';
  };
  fake.pause = pageReplacement as never;
  expect(fake.pause).toBe(pageReplacement);
  expect(fake.pause).not.toBe(hostWrapper);
  // The page's own replacement is what runs now.
  fake.pause();
  expect(pagePauseCalls).toBe(1);
  expect(fake.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  // Thaw leaves the page replacement INTACT: unwrap only removes the
  // pause when the CURRENT own value is still the host wrapper — a blind
  // delete/restore would clobber the replacement (control below proves
  // the unreplaced twin still unwraps via the delete path).
  expect(fake.playState).toBe('paused'); // page pause not resurrected
  expect(Object.hasOwn(fake, 'pause')).toBe(true);
  expect(fake.pause).toBe(pageReplacement);
  expect(control.playState).toBe('running'); // control replayed
  expect(Object.hasOwn(control, 'pause')).toBe(false);
  expect(control.pause).toBe(p.FakeAnimation.prototype.pause);
  // And the replacement still works after the thaw.
  fake.play();
  expect(fake.playState).toBe('running');
  fake.pause();
  expect(pagePauseCalls).toBe(2);
  expect(fake.playState).toBe('paused');
});

it('WAAPI-created animations while paused are host-tracked at creation, and a page pause among them is not resurrected', () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_set_paused(true);
  const el = new p.FakeElement();
  // Both start RUNNING (FakeAnimation default) through the WRAPPED
  // Element.prototype.animate: creation while paused host-pauses and
  // tracks each one immediately (no sweep needed).
  const pagePaused = el.animate({}, { id: 'waapi-page-paused' });
  const control = el.animate({}, { id: 'waapi-control' });
  expect(pagePaused.playState).toBe('paused');
  expect(control.playState).toBe('paused');
  expect(Object.hasOwn(control, 'pause')).toBe(true); // wrapped at creation
  // The page pauses ONE of them for its own reasons during the host pause…
  // (Its direct play() is host-re-paused at once by the now-live
  // Animation.prototype wrapper; the own pause() below is the page pause
  // that keeps the thaw from resurrecting it.)
  pagePaused.play();
  expect(pagePaused.playState).toBe('paused');
  pagePaused.pause();
  expect(pagePaused.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  // …the thaw replays only the control; the page-paused WAAPI animation
  // stays paused, and both unwrap back to prototype pause via delete.
  expect(pagePaused.playState).toBe('paused');
  expect(control.playState).toBe('running');
  expect(Object.hasOwn(pagePaused, 'pause')).toBe(false);
  expect(Object.hasOwn(control, 'pause')).toBe(false);
  expect(control.pause).toBe(p.FakeAnimation.prototype.pause);
  // No-timeline-arg leg (round-25): animate() called WITHOUT any timeline
  // argument (single-arg and options-only forms) while paused at host rate 2
  // must still be host-paused + rate-synced at creation by the animate wrap
  // alone — the fake's constructor no longer fires the timeline setter trap
  // during construction, so a deleted animate wrap leaves these RUNNING at
  // rate 1. (The fake's internal plumbing passes `undefined` as the timeline
  // slot; that must not reintroduce the construction-time trap.)
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  const noArg = el.animate({});
  expect(noArg.playState).toBe('paused');
  expect(noArg.playbackRate).toBe(2);
  const bare = el.animate();
  expect(bare.playState).toBe('paused');
  expect(bare.playbackRate).toBe(2);
  win.__truongpaper_set_paused(false);
  expect(noArg.playState).toBe('running');
  expect(bare.playState).toBe('running');
});

it('direct Animation play()/reverse() while paused re-pauses and rate-syncs', () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  // Construct through window.Animation — the preload's WRAPPED
  // constructor, not the native fake directly: `new Animation(...)`
  // autoplays without calling play(), so only the constructor wrap can
  // catch it. Constructing the native class would bypass that wrapper
  // entirely and leave autopause/rate at construction unproven.
  type AnimCtor = new (keyframes?: unknown, timeline?: unknown, options?: { id?: string }) => InstanceType<typeof p.FakeAnimation>;
  const Anim = (win as unknown as { Animation: AnimCtor }).Animation;
  const anim = new Anim({}, undefined, { id: 'direct-anim' });
  // Constructor wrap executed: auto-paused at creation, rate synced.
  expect(anim.playState).toBe('paused');
  expect(anim.playbackRate).toBe(2);
  // A direct WAAPI start escapes every sweep: only the
  // Animation.prototype play/reverse wrap can catch it.
  anim.play();
  expect(anim.playState).toBe('paused'); // immediately host-re-paused
  expect(anim.playbackRate).toBe(2); // rate-synced to the current speed
  anim.reverse();
  expect(anim.playState).toBe('paused');
  // Sign-aware sync: native reverse() negated the rate to -2, and the
  // wrap preserves that sign (magnitude overwritten with the host rate).
  expect(anim.playbackRate).toBe(-2);
  // Host-tracked: the thaw replays it (at the synced, signed rate).
  win.__truongpaper_set_paused(false);
  expect(anim.playState).toBe('running');
  expect(anim.playbackRate).toBe(-2);
  // Reveal exemption through the constructor wrap: the host's reveal
  // animation is neither auto-paused nor rate-synced at construction,
  // and its later play()/reverse() while paused escape the wrap too.
  win.__truongpaper_set_paused(true);
  const revealAnim = new Anim({}, undefined, { id: 'truongpaper-reveal' });
  expect(revealAnim.playState).toBe('running');
  expect(revealAnim.playbackRate).toBe(1);
  revealAnim.play();
  expect(revealAnim.playState).toBe('running');
  revealAnim.reverse();
  expect(revealAnim.playState).toBe('running');
  expect(revealAnim.playbackRate).toBe(-1); // native negation only, no host sync
  win.__truongpaper_set_paused(false);
  // No-new: calling the wrapped constructor as a plain function is a
  // TypeError, like the native Animation constructor.
  let thrown: unknown;
  try { (Anim as unknown as (id?: string) => unknown)('no-new'); } catch (e) { thrown = e; }
  expect((thrown as Error).name).toBe('TypeError');
  expect((thrown as Error).message).toMatch(/Animation constructor requires 'new'/);
  // Subclass: new.target is forwarded, so the instance carries the
  // subclass prototype AND still gets the construction-time pause/rate.
  win.__truongpaper_set_paused(true);
  class SubAnim extends Anim {}
  const sub = new SubAnim({}, undefined, { id: 'sub-anim' });
  expect(sub).toBeInstanceOf(SubAnim);
  expect(sub).toBeInstanceOf(p.FakeAnimation);
  expect(sub.playState).toBe('paused');
  expect(sub.playbackRate).toBe(2);
  // Native-reverse isolation: seed a NON-host raw rate directly on the
  // native slot (rateLevel), bypassing the playbackRate setter trap.
  // The fake reverse() negates that raw slot directly too, so the ONLY
  // thing that can restore the host magnitude afterwards is the
  // play/reverse WRAP's own sign sync — with the wrap deleted this
  // would stay at the raw -5 instead of landing on -2.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  const iso = new Anim({}, undefined, { id: 'reverse-isolation-anim' });
  // Seed AFTER the pause sweep (which would itself re-sync the rate):
  (iso as unknown as { rateLevel: number }).rateLevel = 5; // native slot, no trap
  iso.reverse();
  expect(iso.playbackRate).toBe(-2); // wrap sync: magnitude 2, sign from native -5
  expect(iso.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  // Zero-rate reverse at host rate 1: seed the raw slot to a genuine 0
  // (direct write — `anim.playbackRate = 0` would route through the
  // setter trap, which immediately re-syncs 0 back to the host rate 1
  // and the zero sign branch would never actually execute). Native
  // reverse lands at -1; with rate === 1 the wrap leaves the rate
  // alone — direction kept.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 1 });
  win.__truongpaper_set_paused(false);
  win.__truongpaper_set_paused(true);
  const zero = new Anim({}, undefined, { id: 'zero-anim' });
  expect(zero.playState).toBe('paused');
  (zero as unknown as { rateLevel: number }).rateLevel = 0;
  expect(zero.playbackRate).toBe(0);
  zero.reverse();
  expect(zero.playbackRate).toBe(-1);
  expect(zero.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  // Zero-rate reverse at host rate 2 (sign-sync): starting from a
  // genuine raw 0, native reverse lands at -1, and the wrap must
  // overwrite only the MAGNITUDE — playbackRate -2 (not +2, not the
  // leftover -1) — while re-pausing immediately.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  const zero2 = new Anim({}, undefined, { id: 'zero-rate2-anim' });
  expect(zero2.playState).toBe('paused');
  expect(zero2.playbackRate).toBe(2);
  (zero2 as unknown as { rateLevel: number }).rateLevel = 0;
  expect(zero2.playbackRate).toBe(0);
  zero2.reverse();
  expect(zero2.playbackRate).toBe(-2);
  expect(zero2.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  expect(zero2.playState).toBe('running');
  expect(zero2.playbackRate).toBe(-2);
});

it('playbackRate setter traps install on real prototype accessors: script assignment while paused re-syncs magnitude (sign preserved); unpaused passes through', async () => {
  const p = page();
  const { win, idle } = p;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  const el = new p.FakeElement();
  // Animation trap: FakeAnimation now exposes a PROTOTYPE playbackRate
  // accessor, so the preload's trap installs (a plain field would leave
  // rateDesc null and this assignment would stick at 7).
  const anim = el.animate({}, { id: 'rate-trap-anim' });
  expect(anim.playState).toBe('paused');
  anim.playbackRate = 7;
  expect(anim.playbackRate).toBe(2); // delegated natively, then re-synced (paused)
  anim.playbackRate = -7;
  expect(anim.playbackRate).toBe(-2); // sign preserved, magnitude = host rate
  // Media trap: same contract on HTMLMediaElement.prototype.playbackRate.
  await idle.play(); // deferred while paused
  idle.playbackRate = 9;
  expect(idle.playbackRate).toBe(2);
  idle.playbackRate = -9;
  expect(idle.playbackRate).toBe(-2);
  // Reveal animation is EXEMPT from the animation trap.
  const revealAnim = el.animate({}, { id: 'truongpaper-reveal' });
  revealAnim.playbackRate = 7;
  expect(revealAnim.playbackRate).toBe(7);
  // Unpaused at host rate 1: assignments pass through untouched.
  win.__truongpaper_set_paused(false);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 1 });
  anim.playbackRate = 5;
  expect(anim.playbackRate).toBe(5);
  idle.playbackRate = 5;
  expect(idle.playbackRate).toBe(5);
});

it('updatePlaybackRate is wrapped: host-rate escape while paused or rate≠1 re-syncs magnitude (sign preserved); unpaused rate-1 passes through; reveal exempt', () => {
  const p = page();
  const { win } = p;
  // Wrap installed on the prototype (the fake now exposes a real native
  // updatePlaybackRate, so the preload's install guard passes).
  const proto = p.FakeAnimation.prototype as unknown as Record<string, unknown>;
  expect(typeof proto.updatePlaybackRate).toBe('function');
  expect((proto.updatePlaybackRate as { __truongpaperWrapped?: boolean }).__truongpaperWrapped).toBe(true);
  const el = new p.FakeElement();
  // Paused, host rate 1: updatePlaybackRate bypasses the setter trap, so
  // only the wrap can pull the escaped rate back to the host magnitude.
  win.__truongpaper_set_paused(true);
  const anim = el.animate({}, { id: 'upd-rate-anim' });
  expect(anim.playState).toBe('paused');
  anim.updatePlaybackRate(7);
  expect(anim.playbackRate).toBe(1); // wrap re-synced magnitude to host rate 1
  anim.updatePlaybackRate(-7);
  expect(anim.playbackRate).toBe(-1); // sign preserved, magnitude = host rate
  // Unpaused but host rate 2: the wrap still fires (rate !== 1 branch).
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(false);
  expect(anim.playbackRate).toBe(-2); // sign kept from the -7 above; magnitude re-synced to host 2
  anim.updatePlaybackRate(7);
  expect(anim.playbackRate).toBe(2);
  anim.updatePlaybackRate(-7);
  expect(anim.playbackRate).toBe(-2);
  // Unpaused at host rate 1: pass-through, the assigned rate stands.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 1 });
  anim.updatePlaybackRate(7);
  expect(anim.playbackRate).toBe(7);
  // Reveal animation is EXEMPT from the updatePlaybackRate wrap too.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  const revealAnim = el.animate({}, { id: 'truongpaper-reveal' });
  revealAnim.updatePlaybackRate(7);
  expect(revealAnim.playbackRate).toBe(7);
  win.__truongpaper_set_paused(false);
});

it('Animation constructor form (keyframes, timeline, {id}): multi-arg forwarding verbatim into the native fake, subclass new.target preserved', () => {
  const p = page();
  const { win } = p;
  type AnimCtor = new (...args: unknown[]) => InstanceType<typeof p.FakeAnimation>;
  const Anim = (win as unknown as { Animation: AnimCtor }).Animation;
  const keyframes = [{ transform: 'none' }];
  const timeline = { currentTime: 42 };
  const options = { id: 'ctor-form-anim' };
  const anim = new Anim(keyframes, timeline, options);
  // id comes from the THIRD argument's options (real WAAPI form) — a fake
  // reading id from arg 0 would produce '' here.
  expect(anim.id).toBe('ctor-form-anim');
  expect(anim.keyframes).toBe(keyframes);
  expect(anim.timelineArg).toBe(timeline);
  expect(anim.receivedArgs).toEqual([keyframes, timeline, options]);
  expect(anim.receivedArgs[2]).toBe(options); // identity, not a copy
  // While paused at host rate 2 the wrap still forwards every argument
  // verbatim AND applies construction-time pause/rate.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  const pausedAnim = new Anim(keyframes, timeline, options);
  expect(pausedAnim.receivedArgs).toEqual([keyframes, timeline, options]);
  expect(pausedAnim.id).toBe('ctor-form-anim');
  expect(pausedAnim.playState).toBe('paused');
  expect(pausedAnim.playbackRate).toBe(2);
  // Subclass: new.target forwarded — prototype chain intact, args intact.
  class SubAnim extends Anim {}
  const sub = new SubAnim(keyframes, timeline, { id: 'sub-form-anim' });
  expect(sub).toBeInstanceOf(SubAnim);
  expect(sub).toBeInstanceOf(p.FakeAnimation);
  expect(sub.id).toBe('sub-form-anim');
  expect(sub.receivedArgs).toHaveLength(3);
  expect(sub.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
});

it('timeline/startTime assignment while paused is trapped: re-pauses and rate-syncs (traps execute on real accessors)', () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  // WAAPI-created while paused: constructor/creation wrap host-pauses it,
  // which installs the instance timing traps over the FakeAnimation
  // PROTOTYPE accessors (timeline/startTime setters).
  const el = new p.FakeElement();
  const anim = el.animate({}, { id: 'timing-anim' });
  expect(anim.playState).toBe('paused');
  expect(anim.playbackRate).toBe(2);
  expect(Object.hasOwn(anim, 'startTime')).toBe(true); // trap installed on the instance
  expect(Object.hasOwn(anim, 'timeline')).toBe(true);
  expect(Object.hasOwn(anim, 'currentTime')).toBe(true); // round-20 #98: the third timing trap
  // The native setters simulate a restart (playState running, wrong
  // rate): only the trap can re-pause + rate-sync them while paused.
  anim.playbackRate = 7;
  anim.startTime = 250;
  expect(anim.startTime).toBe(250); // native value landed
  expect(anim.playState).toBe('paused'); // trap re-paused
  expect(anim.playbackRate).toBe(2); // trap rate-synced to host rate
  const fakeTimeline = { currentTime: 0 };
  anim.playbackRate = 3;
  anim.timeline = fakeTimeline;
  expect(anim.timeline).toBe(fakeTimeline);
  expect(anim.playState).toBe('paused');
  expect(anim.playbackRate).toBe(2);
  // currentTime seek assignment (round-20 #98): the native setter restarts
  // the paused animation at the wrong rate — only the currentTime trap
  // re-pauses + rate-syncs it while host-paused (a plain-field fake left
  // desc.set undefined, so this leg could never install or fail).
  anim.playbackRate = 7;
  anim.currentTime = 4200;
  expect(anim.currentTime).toBe(4200); // native seek landed
  expect(anim.playState).toBe('paused'); // trap re-paused
  expect(anim.playbackRate).toBe(2); // trap rate-synced to host rate
  // Thaw replays the trapped animation and REMOVES the per-instance
  // timing traps: a later timeline/startTime assignment is native-only
  // (stays running — a surviving timing trap would re-pause it). The
  // PROTOTYPE playbackRate trap is permanent, though: with host rate 2
  // still active it re-syncs a script assignment even unpaused (the
  // `paused || rate !== 1` condition) — corrected pin: this leg used to
  // expect the raw 5 because the fake had no prototype accessor for the
  // trap to install on, a state no real browser reaches.
  win.__truongpaper_set_paused(false);
  expect(anim.playState).toBe('running');
  expect(Object.hasOwn(anim, 'startTime')).toBe(false); // trap deleted at thaw, prototype accessor back
  expect(Object.hasOwn(anim, 'currentTime')).toBe(false); // currentTime trap likewise deleted
  anim.playbackRate = 5;
  anim.startTime = 10;
  expect(anim.playState).toBe('running');
  expect(anim.playbackRate).toBe(2); // prototype rate trap re-synced to host rate 2
});

it('prototype-level seek traps isolated: a NEVER-SWEPT animation (no per-instance traps) is still re-paused + rate-synced on seek while host-paused', () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  // Each prototype trap gets a FRESH never-swept element (round-25): the
  // first caught seek installs PER-INSTANCE traps via hostPauseAnimation,
  // which would contaminate later legs on the same element — a deleted
  // prototype startTime/timeline trap would still pass behind the instance
  // traps installed by the currentTime leg. Fresh element + hasOwn===false
  // precondition per leg isolates THIS prototype trap as the only catcher.
  const makeStray = () => {
    const stray = new p.FakeAnimation();
    expect(stray.playState).toBe('running'); // pause sweep cannot reach it
    expect(Object.hasOwn(stray, 'currentTime')).toBe(false);
    expect(Object.hasOwn(stray, 'startTime')).toBe(false);
    expect(Object.hasOwn(stray, 'timeline')).toBe(false);
    return stray;
  };
  // Leg 1 — currentTime prototype trap.
  const ctStray = makeStray();
  ctStray.currentTime = 4200;
  expect(ctStray.currentTime).toBe(4200); // native seek landed
  expect(ctStray.playState).toBe('paused');
  expect(ctStray.playbackRate).toBe(2);
  // Leg 2 — startTime prototype trap, isolated on a fresh element.
  const stStray = makeStray();
  stStray.startTime = 250;
  expect(stStray.startTime).toBe(250); // native assignment landed
  expect(stStray.playState).toBe('paused');
  expect(stStray.playbackRate).toBe(2);
  // Leg 3 — timeline prototype trap, isolated on a fresh element.
  const tlStray = makeStray();
  const timeline = { currentTime: 0 };
  tlStray.timeline = timeline;
  expect(tlStray.timeline).toBe(timeline); // native assignment landed
  expect(tlStray.playState).toBe('paused');
  expect(tlStray.playbackRate).toBe(2);
  // Unpaused assignments pass through untouched (no re-pause), fresh element.
  win.__truongpaper_set_paused(false);
  const freeStray = makeStray();
  freeStray.currentTime = 99;
  expect(freeStray.currentTime).toBe(99);
  expect(freeStray.playState).toBe('running');
});

it('prototype seek-trap REVEAL exemption: a truongpaper-reveal stray seek while host-paused is NOT re-paused/rate-synced', () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  // Constructed directly (never swept, no per-instance traps) with the
  // reveal id, via the wrapped constructor: exempt at creation.
  type AnimCtor = new (keyframes?: unknown, timeline?: unknown, options?: { id?: string }) => InstanceType<typeof p.FakeAnimation>;
  const Anim = (win as unknown as { Animation: AnimCtor }).Animation;
  const revealAnim = new Anim({}, undefined, { id: 'truongpaper-reveal' });
  expect(revealAnim.playState).toBe('running');
  expect(revealAnim.playbackRate).toBe(1);
  expect(Object.hasOwn(revealAnim, 'currentTime')).toBe(false);
  // Seeks that re-pause + rate-sync every non-reveal stray (twin above)
  // must pass the reveal through untouched: native seek lands, the
  // animation keeps RUNNING at its OWN rate.
  revealAnim.currentTime = 4200;
  expect(revealAnim.currentTime).toBe(4200);
  expect(revealAnim.playState).toBe('running');
  expect(revealAnim.playbackRate).toBe(1);
  revealAnim.startTime = 250;
  expect(revealAnim.startTime).toBe(250);
  expect(revealAnim.playState).toBe('running');
  expect(revealAnim.playbackRate).toBe(1);
  const timeline = { currentTime: 0 };
  revealAnim.timeline = timeline;
  expect(revealAnim.timeline).toBe(timeline);
  expect(revealAnim.playState).toBe('running');
  expect(revealAnim.playbackRate).toBe(1);
  // Control in the same paused stretch: a non-reveal stray IS caught.
  const stray = new p.FakeAnimation();
  stray.currentTime = 99;
  expect(stray.playState).toBe('paused');
  expect(stray.playbackRate).toBe(2);
});

it('Media isConnected legs: SPA removal while paused parks intent (thaw must not replay the detached ghost); a same-pause move restores it; was-playing moves re-track; never-connected pool media is never pruned', async () => {
  const p = page();
  const { win, playing } = p;
  const observer = p.mutationObservers[0];
  const fireRecords = (records: unknown[]) => observer.cb(records as never);
  await playing.play();
  expect(playing.paused).toBe(false);
  expect(playing.isConnected).toBe(true);
  win.__truongpaper_set_paused(true);
  expect(playing.paused).toBe(true); // host pause recorded the intent
  // SPA REMOVAL while paused: disconnect + removal record parks the
  // resume intent OUT of playingMedia (dropRemovedMediaNodes)…
  playing.isConnected = false;
  fireRecords([{ target: p.root, removedNodes: [playing], addedNodes: [] }]);
  // …so the thaw must NOT replay the detached ghost.
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(true);
  // Reinsertion AFTER the thaw: the parked intent restores and resumes
  // now (reattachDetachedMedia's thaw-already-passed leg).
  playing.isConnected = true;
  fireRecords([{ target: p.root, addedNodes: [playing], removedNodes: [] }]);
  expect(playing.paused).toBe(false);
  // MOVE-WHILE-PAUSED leg: pause again, remove + reinsert within the
  // same paused stretch — the thaw then resumes it (intent restored
  // into playingMedia while still paused).
  win.__truongpaper_set_paused(true);
  expect(playing.paused).toBe(true);
  playing.isConnected = false;
  fireRecords([{ target: p.root, removedNodes: [playing], addedNodes: [] }]);
  playing.isConnected = true;
  fireRecords([{ target: p.root, addedNodes: [playing], removedNodes: [] }]);
  expect(playing.paused).toBe(true); // still frozen until thaw
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(false); // resumed by the restored intent
  // WAS-PLAYING move: removed + reinserted while actually playing (no
  // host pause, no deferred intent) — the was-playing park must
  // re-track it so later host pauses reach it again.
  playing.isConnected = false;
  fireRecords([{ target: p.root, removedNodes: [playing], addedNodes: [] }]);
  playing.isConnected = true;
  fireRecords([{ target: p.root, addedNodes: [playing], removedNodes: [] }]);
  win.__truongpaper_set_paused(true);
  expect(playing.paused).toBe(true); // re-tracked: the sweep reaches it
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(false);
  // WAS-PLAYING SHADOW-TREE leg: shadow media reached ONLY via
  // activeMedia (a play dispatched through its shadow root), never via
  // the document querySelectorAll fixture — a remove + reinsert move
  // while actually playing (records targeting the shadow root through
  // the shared observer) parks its was-playing state and re-tracks it,
  // so the next host pause reaches it again.
  const shadowHost = new p.FakeElement();
  const shadowRoot = shadowHost.attachShadow({ mode: 'open' });
  const shadowMedia = new p.Media();
  shadowRoot.elements.push(shadowMedia);
  // Precondition: this element is NOT in the document fixture set — only
  // the shadow play dispatch can have tracked it.
  expect(p.document.querySelectorAll('video')).not.toContain(shadowMedia);
  shadowMedia.paused = false;
  shadowRoot.dispatch('play', { target: shadowHost, composedPath: () => [shadowMedia, shadowRoot, shadowHost] });
  expect(shadowMedia.paused).toBe(false);
  // Move while playing: removal + reinsertion records on the shadow root.
  shadowMedia.isConnected = false;
  fireRecords([{ target: shadowRoot, removedNodes: [shadowMedia], addedNodes: [] }]);
  shadowMedia.isConnected = true;
  fireRecords([{ target: shadowRoot, removedNodes: [], addedNodes: [shadowMedia] }]);
  // Re-tracked: the host pause sweep reaches it (via activeMedia)…
  win.__truongpaper_set_paused(true);
  expect(shadowMedia.paused).toBe(true);
  // …and the thaw replays it.
  win.__truongpaper_set_paused(false);
  expect(shadowMedia.paused).toBe(false);
  // POOL leg: never-connected media (isConnected=false from birth, a
  // detached `new Audio()` voice) is NEVER pruned as DOM media — it is
  // pause-swept and thaw-resumed like any tracked playing element.
  const pool = new p.Media();
  pool.isConnected = false;
  await pool.play();
  expect(pool.paused).toBe(false);
  win.__truongpaper_set_paused(true);
  expect(pool.paused).toBe(true);
  win.__truongpaper_set_paused(false);
  expect(pool.paused).toBe(false); // resumed despite never connecting
});

it('document sweeps reach untracked autoplay media via querySelectorAll only — volume-synced, but never play()-tracked for resume replay', async () => {
  const { win, playing, idle } = page();
  win.__truongpaper_set_paused(true);
  // Untracked autoplay: the element starts raw, bypassing the play()
  // wrapper (no trackMedia), and stops raw while paused (no wrapper pause).
  idle.paused = false;
  idle.paused = true;
  // Tracked control: a suppressed play() while paused IS deferred for resume.
  await playing.play();
  expect(playing.paused).toBe(true);
  // The set_volume sweep covers the whole document set (querySelectorAll),
  // so the untracked element's level syncs like the tracked one's…
  win.__truongpaper_set_volume(0.5);
  expect(idle.outputLevel()).toBeCloseTo(0.5);
  expect(playing.outputLevel()).toBeCloseTo(0.5);
  win.__truongpaper_set_paused(false);
  // …but resume replay comes only from the play()-tracked deferred set:
  // the tracked element replays, the untracked one stays paused.
  expect(playing.paused).toBe(false);
  expect(idle.paused).toBe(true);
  // Later volume changes still reach idle through the sweep alone.
  win.__truongpaper_set_volume(0.25);
  expect(idle.outputLevel()).toBeCloseTo(0.25);
});

it('scales a wallpaper’s own media mix and Web Audio output without changing project levels', async () => {
  const { win, playing, AudioNode } = page();
  const master = { gain: { value: 1 } };
  const context = {
    destination: {},
    state: 'running',
    createGain: () => master,
    addEventListener: vi.fn(),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  const node = new AudioNode(context);
  win.__truongpaper_set_volume(0.25);
  playing.volume = 0.6;
  await playing.play();
  expect(playing.volume).toBe(0.6);
  expect(playing.outputLevel()).toBeCloseTo(0.15);
  expect(node.connect(context.destination)).toBe(context.destination);
  expect(AudioNode.nativeConnect).toHaveBeenLastCalledWith(master);
  expect(master.gain.value).toBe(0.25);

  // Pausing suspends the registered context and zeroes the master gain;
  // resuming restores both.
  win.__truongpaper_set_paused(true);
  expect(context.suspend).toHaveBeenCalledTimes(1);
  expect(master.gain.value).toBe(0);
  win.__truongpaper_set_paused(false);
  expect(context.resume).toHaveBeenCalledTimes(1);
  expect(master.gain.value).toBe(0.25);

  const mediaSource = new AudioNode(context, playing);
  mediaSource.connect(context.destination);
  expect(playing.outputLevel()).toBe(0.6);

  win.__truongpaper_set_volume(0);
  expect(playing.outputLevel()).toBe(0.6); // Web Audio output is muted once, at the master node.
  expect(master.gain.value).toBe(0);
  node.disconnect(context.destination);
  expect(AudioNode.nativeDisconnect).toHaveBeenCalledWith(master);
});

it('media volume trap DELEGATES out-of-range assignments to the native setter, which throws IndexSizeError (project level unchanged)', async () => {
  const { win, playing } = page();
  win.__truongpaper_set_volume(0.25);
  playing.volume = 0.6; // in-range: trap stores the project level
  await playing.play();
  expect(playing.volume).toBe(0.6);
  expect(playing.outputLevel()).toBeCloseTo(0.15);
  // Out-of-range HIGH: the trap delegates to the native setter, whose
  // restricted-double range check throws — the throw must propagate to
  // the assigning script (not be swallowed/clamped by the trap), and
  // neither the project level nor the output changes.
  let thrownHigh: unknown;
  try { playing.volume = 2; } catch (e) { thrownHigh = e; }
  expect((thrownHigh as Error).name).toBe('IndexSizeError');
  expect((thrownHigh as Error).message).toMatch(/outside the range \[0, 1\]/);
  expect(playing.volume).toBe(0.6);
  expect(playing.outputLevel()).toBeCloseTo(0.15);
  // Out-of-range LOW: same delegation throw.
  let thrownLow: unknown;
  try { playing.volume = -0.1; } catch (e) { thrownLow = e; }
  expect((thrownLow as Error).name).toBe('IndexSizeError');
  expect(playing.volume).toBe(0.6);
  // Boundary values are in-range and store normally through the trap.
  playing.volume = 1;
  expect(playing.volume).toBe(1);
  expect(playing.outputLevel()).toBeCloseTo(0.25);
  playing.volume = 0;
  expect(playing.volume).toBe(0);
  expect(playing.outputLevel()).toBe(0);
});

it('connect() to a non-destination passes through, disconnect() with no args passes through, and a closed context drops its master node', () => {
  const p = page();
  const { win, AudioNode } = p;
  let gainCreations = 0;
  const stateListeners: Array<() => void> = [];
  const context = {
    destination: {},
    state: 'running',
    createGain: vi.fn(() => { gainCreations += 1; return { gain: { value: 1 } }; }),
    addEventListener: vi.fn((_type: string, cb: () => void) => { stateListeners.push(cb); }),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  win.__truongpaper_set_volume(0.5);
  const node = new AudioNode(context);
  const otherDestination = { gain: { value: 1 } };
  // Non-destination connect: native passthrough to the given node (no master
  // routing, no gain created), returning that destination.
  expect(node.connect(otherDestination)).toBe(otherDestination);
  expect(AudioNode.nativeConnect).toHaveBeenLastCalledWith(otherDestination);
  expect(gainCreations).toBe(0);
  // Destination connect creates the master (gain created once, statechange
  // listener registered for closed-context cleanup).
  expect(node.connect(context.destination)).toBe(context.destination);
  expect(gainCreations).toBe(1);
  expect(stateListeners).toHaveLength(1);
  // disconnect() with NO argument: native passthrough (disconnect-everything
  // semantics), NOT a master-targeted disconnect — and it must arrive with
  // NO arguments at all (the harness stub now forwards rest args verbatim).
  AudioNode.nativeDisconnect.mockClear();
  (node as unknown as { disconnect(): void }).disconnect();
  expect(AudioNode.nativeDisconnect.mock.calls).toEqual([[]]);
  // Explicit destination disconnect still routes through the master.
  AudioNode.nativeDisconnect.mockClear();
  node.disconnect(context.destination);
  expect(AudioNode.nativeDisconnect.mock.calls).toHaveLength(1);
  expect(AudioNode.nativeDisconnect.mock.calls[0][0]).not.toBe(context.destination);
  // Closed-context cleanup: firing statechange with state 'closed' drops the
  // master from the registry, so the next destination connect builds a NEW
  // master (second createGain) instead of reusing the dead context's node.
  context.state = 'closed';
  for (const cb of stateListeners) cb();
  context.state = 'running';
  const node2 = new AudioNode(context);
  node2.connect(context.destination);
  expect(gainCreations).toBe(2);
});

it('connect/disconnect forward extra port arguments to the native calls (master-routed and passthrough)', () => {
  const { win, AudioNode } = page();
  const master = { gain: { value: 1 } };
  const context = {
    destination: {},
    state: 'running',
    createGain: vi.fn(() => master),
    addEventListener: vi.fn(),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  win.__truongpaper_set_volume(0.5);
  const node = new AudioNode(context);
  const portA = { name: 'portA' };
  const portB = { name: 'portB' };
  // Destination connect, EXACT sequence: native first receives
  // (master -> destination) with NO ports (master creation), then
  // (node -> master) with BOTH extra ports forwarded verbatim — nothing
  // else, in that order.
  AudioNode.nativeConnect.mockClear();
  expect(node.connect(context.destination, portA, portB)).toBe(context.destination);
  expect(AudioNode.nativeConnect.mock.calls).toContainEqual([master, portA, portB]);
  expect(AudioNode.nativeConnect.mock.calls).toEqual([[context.destination], [master, portA, portB]]);
  // Non-destination connect: pure passthrough, ports included.
  AudioNode.nativeConnect.mockClear();
  const other = { gain: { value: 1 } };
  expect(node.connect(other, portA)).toBe(other);
  expect(AudioNode.nativeConnect.mock.calls).toEqual([[other, portA]]);
  // Disconnect from the destination routes through the master WITH ports…
  AudioNode.nativeDisconnect.mockClear();
  node.disconnect(context.destination, portA, portB);
  expect(AudioNode.nativeDisconnect.mock.calls).toEqual([[master, portA, portB]]);
  // …disconnect() with no args forwards NO arguments (disconnect-all)…
  AudioNode.nativeDisconnect.mockClear();
  (node as unknown as { disconnect(): void }).disconnect();
  expect(AudioNode.nativeDisconnect.mock.calls).toEqual([[]]);
  // …and a non-destination disconnect passes through with its ports.
  AudioNode.nativeDisconnect.mockClear();
  node.disconnect(other, portA);
  expect(AudioNode.nativeDisconnect.mock.calls).toEqual([[other, portA]]);
  // Offline branch, exact: a context with startRendering bypasses master
  // routing entirely — connect is a pure passthrough to the ORIGINAL
  // destination WITH its ports, and no master gain is ever created.
  const offline = {
    destination: {},
    state: 'running',
    startRendering: vi.fn(),
    createGain: vi.fn(() => master),
    addEventListener: vi.fn(),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  const offlineNode = new AudioNode(offline);
  AudioNode.nativeConnect.mockClear();
  expect(offlineNode.connect(offline.destination, portA, portB)).toBe(offline.destination);
  expect(AudioNode.nativeConnect.mock.calls).toEqual([[offline.destination, portA, portB]]);
  expect(offline.createGain).not.toHaveBeenCalled();
  // The other bypass side: a context WITHOUT a resume function (typeof
  // resume !== 'function') also passes through untouched, ports included.
  const noResume = {
    destination: {},
    state: 'running',
    createGain: vi.fn(() => master),
    addEventListener: vi.fn(),
  };
  const noResumeNode = new AudioNode(noResume);
  AudioNode.nativeConnect.mockClear();
  expect(noResumeNode.connect(noResume.destination, portA)).toBe(noResume.destination);
  expect(AudioNode.nativeConnect.mock.calls).toEqual([[noResume.destination, portA]]);
  expect(noResume.createGain).not.toHaveBeenCalled();
});

it('round-29 #16: routed-media offline/no-resume leg — a media element routed into an offline (or no-resume) graph is marked routed (project level unscaled), not master-scaled', async () => {
  const { win, AudioNode, playing, idle } = page();
  const master = { gain: { value: 1 } };
  win.__truongpaper_set_volume(0.25);
  playing.volume = 0.6;
  await playing.play();
  expect(playing.outputLevel()).toBeCloseTo(0.15); // master-scaled pre-routing
  // Offline context (startRendering present): connect bypasses master
  // routing (passthrough, no gain created) BUT the media-element node
  // still routes its element — the routed mark must land BEFORE the
  // offline branch, so syncMedia stops master-scaling the element.
  const offline = {
    destination: {},
    state: 'running',
    startRendering: vi.fn(),
    createGain: vi.fn(() => master),
    addEventListener: vi.fn(),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  const offlineSource = new AudioNode(offline, playing);
  AudioNode.nativeConnect.mockClear();
  expect(offlineSource.connect(offline.destination)).toBe(offline.destination);
  expect(AudioNode.nativeConnect.mock.calls).toEqual([[offline.destination]]); // passthrough, no master hop
  expect(offline.createGain).not.toHaveBeenCalled();
  expect(playing.outputLevel()).toBeCloseTo(0.6); // routed: project level, NOT 0.6*0.25
  expect(playing.volume).toBe(0.6); // project level unchanged either way
  // No-resume twin on a second element: same routed marking.
  idle.volume = 0.5;
  await idle.play();
  expect(idle.outputLevel()).toBeCloseTo(0.125); // 0.5 * 0.25 master
  const noResume = {
    destination: {},
    state: 'running',
    createGain: vi.fn(() => master),
    addEventListener: vi.fn(),
  };
  const noResumeSource = new AudioNode(noResume, idle);
  expect(noResumeSource.connect(noResume.destination)).toBe(noResume.destination);
  expect(noResume.createGain).not.toHaveBeenCalled();
  expect(idle.outputLevel()).toBeCloseTo(0.5); // routed: unscaled
  // Master changes no longer scale either routed element.
  win.__truongpaper_set_volume(0);
  expect(playing.outputLevel()).toBeCloseTo(0.6);
  expect(idle.outputLevel()).toBeCloseTo(0.5);
});

it('AudioNode native calls keep the originating NODE as receiver (only the master→destination hookup receives on the master)', () => {
  const { win, AudioNode } = page();
  const master = { gain: { value: 1 } };
  const context = {
    destination: {},
    state: 'running',
    createGain: vi.fn(() => master),
    addEventListener: vi.fn(),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  win.__truongpaper_set_volume(0.5);
  const node = new AudioNode(context);
  const other = { gain: { value: 1 } };
  // Destination connect: exactly two native calls — master→destination
  // (receiver: the MASTER, the one routing hookup) then node→master
  // (receiver: the page's NODE, master only as the argument).
  node.connect(context.destination);
  expect(AudioNode.connectReceivers).toEqual([master, node]);
  expect(AudioNode.nativeConnect.mock.calls).toEqual([[context.destination], [master]]);
  // Passthrough connect: receiver stays the node.
  node.connect(other);
  expect(AudioNode.connectReceivers).toEqual([master, node, node]);
  // Master-routed disconnect: master is the ARGUMENT, receiver stays node.
  node.disconnect(context.destination);
  expect(AudioNode.disconnectReceivers).toEqual([node]);
  expect(AudioNode.nativeDisconnect.mock.calls.at(-1)).toEqual([master]);
  // Passthrough and no-arg disconnects: receiver node, args verbatim.
  node.disconnect(other);
  expect(AudioNode.disconnectReceivers).toEqual([node, node]);
  expect(AudioNode.nativeDisconnect.mock.calls.at(-1)).toEqual([other]);
  (node as unknown as { disconnect(): void }).disconnect();
  expect(AudioNode.disconnectReceivers).toEqual([node, node, node]);
  expect(AudioNode.nativeDisconnect.mock.calls.at(-1)).toEqual([]);
});

it('a context that closes while paused is pruned and never resumed at thaw (sweep-pruned and direct-thaw alike)', () => {
  const p = page();
  const { win, AudioNode, idle } = p;
  const makeContext = () => {
    const stateListeners: Array<() => void> = [];
    const context = {
      destination: {},
      state: 'running',
      createGain: vi.fn(() => ({ gain: { value: 1 } })),
      addEventListener: vi.fn((_type: string, cb: () => void) => { stateListeners.push(cb); }),
      suspend: vi.fn(async () => {}),
      resume: vi.fn(async () => {}),
    };
    return { context, close: () => { context.state = 'closed'; for (const cb of stateListeners) cb(); } };
  };
  win.__truongpaper_set_volume(0.5);
  // Phase 1: close while paused, then a sweep (animationstart → prune)
  // runs before thaw: the closed context is pruned from the suspended set
  // and thaw must not resume it.
  const first = makeContext();
  new AudioNode(first.context).connect(first.context.destination);
  win.__truongpaper_set_paused(true);
  expect(first.context.suspend).toHaveBeenCalledTimes(1);
  first.close();
  p.fire('animationstart', idle); // sweep: prune drops the closed context
  win.__truongpaper_set_paused(false);
  expect(first.context.resume).toHaveBeenCalledTimes(0);
  // Phase 2: close while paused and thaw with NO intervening sweep: the
  // thaw itself must prune closed contexts rather than resuming them.
  const second = makeContext();
  new AudioNode(second.context).connect(second.context.destination);
  win.__truongpaper_set_paused(true);
  expect(second.context.suspend).toHaveBeenCalledTimes(1);
  second.close();
  win.__truongpaper_set_paused(false);
  expect(second.context.resume).toHaveBeenCalledTimes(0);
});

it('closed-context prune happens AT THE SWEEP, before thaw (sweep-pruned context stays unresumed even if its state flips back)', () => {
  // The 680 pin's phase 1 cannot tell sweep-prune from thaw-prune (both
  // yield "never resumed"). Resurrecting the closed context's state after
  // the sweep isolates the moment: if the sweep already pruned its
  // suspended ref, thaw sees live-running state but no ref — no resume.
  // The no-sweep control proves the same resurrection DOES resume when
  // only the thaw gets to prune (its live check sees it running again).
  const p = page();
  const { win, AudioNode, idle } = p;
  const makeContext = () => {
    const stateListeners: Array<() => void> = [];
    const context = {
      destination: {},
      state: 'running',
      createGain: vi.fn(() => ({ gain: { value: 1 } })),
      addEventListener: vi.fn((_type: string, cb: () => void) => { stateListeners.push(cb); }),
      suspend: vi.fn(async () => {}),
      resume: vi.fn(async () => {}),
    };
    return { context, close: () => { context.state = 'closed'; for (const cb of stateListeners) cb(); } };
  };
  win.__truongpaper_set_volume(0.5);
  // Sweep leg: close while paused, SWEEP (prune), resurrect, thaw.
  const swept = makeContext();
  new AudioNode(swept.context).connect(swept.context.destination);
  win.__truongpaper_set_paused(true);
  expect(swept.context.suspend).toHaveBeenCalledTimes(1);
  swept.close();
  p.fire('animationstart', idle); // sweep: prune drops the closed suspended ref NOW
  swept.context.state = 'running'; // resurrect BEFORE thaw
  win.__truongpaper_set_paused(false);
  expect(swept.context.resume).toHaveBeenCalledTimes(0); // already pruned at the sweep
  // Control leg: identical, minus the sweep — resurrection resumes at thaw.
  const control = makeContext();
  new AudioNode(control.context).connect(control.context.destination);
  win.__truongpaper_set_paused(true);
  expect(control.context.suspend).toHaveBeenCalledTimes(1);
  control.close();
  control.context.state = 'running'; // resurrect before thaw, NO sweep
  win.__truongpaper_set_paused(false);
  expect(control.context.resume).toHaveBeenCalledTimes(1);
});

it('WeakRef suspended set dedupes a context suspended via two paths (resumed exactly once at thaw)', () => {
  // A context can enter suspendedContexts twice while paused: the
  // pause-time master sweep adds one WeakRef, and a destination connect
  // while paused (context still reports running — e.g. its suspend() is
  // async/pending) adds ANOTHER WeakRef for the same context. WeakRef
  // instances are distinct Set keys, so the thaw must dedupe by derefed
  // identity or it resumes the same context twice.
  const p = page();
  const { win, AudioNode } = p;
  const context = {
    destination: {},
    state: 'running',
    createGain: vi.fn(() => ({ gain: { value: 1 } })),
    addEventListener: vi.fn(),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  win.__truongpaper_set_volume(0.5);
  new AudioNode(context).connect(context.destination); // master created while running
  win.__truongpaper_set_paused(true); // sweep path: addSuspendedContext + suspend #1
  expect(context.suspend).toHaveBeenCalledTimes(1);
  new AudioNode(context).connect(context.destination); // connect-while-paused path: suspend #2
  expect(context.suspend).toHaveBeenCalledTimes(2);
  win.__truongpaper_set_paused(false);
  expect(context.resume).toHaveBeenCalledTimes(1); // deduped: exactly one resume
});

it('applies playback speed to media, animations and the frame clock, and the picture controls to the page', async () => {
  const { win, frame, playing, animation, root, clock } = page();
  await playing.play();
  const draw = vi.fn();
  win.requestAnimationFrame(draw);
  frame(1000);
  expect(draw).toHaveBeenLastCalledWith(1000);

  clock.t = 1000;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2, brightness: 0.2, contrast: 1, saturation: 1.5, hueShift: 0, zoom: 1, offsetX: 0, offsetY: 0 });
  expect(playing.playbackRate).toBe(2);
  expect(animation.playbackRate).toBe(2);
  expect(root.style.filter).toBe('brightness(1.2) contrast(1) saturate(1.5) hue-rotate(0rad)');
  expect(root.style.transform).toBe('');

  // The page clock keeps running from where it was, at twice the speed.
  win.requestAnimationFrame(draw);
  frame(1500);
  expect(draw).toHaveBeenLastCalledWith(2000);

  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 1, brightness: 0, contrast: 1, saturation: 1, hueShift: 0, zoom: 1.5, offsetX: 0.2, offsetY: 0 });
  expect(root.style.filter).toBe('');
  expect(root.style.transform).toBe('scale(1.5) translate(10vw, 0vh)');
});

it('negative-rate sweep: rate CHANGES preserve the sign of reversed media AND animations (magnitude follows host rate)', async () => {
  const p = page();
  const { win, playing, animation, reveal } = p;
  await playing.play();
  // Reversed elements (negative native rate) before any host adjustment.
  playing.playbackRate = -1;
  animation.playbackRate = -1;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(playing.playbackRate).toBe(-2); // sign preserved, not flipped to +2
  expect(animation.playbackRate).toBe(-2);
  expect(reveal.playbackRate).toBe(1); // reveal exempt from the sweep
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 0.5 });
  expect(playing.playbackRate).toBe(-0.5);
  expect(animation.playbackRate).toBe(-0.5);
  expect(reveal.playbackRate).toBe(1);
});

it('same-rate adjustment updates still apply filter/transform (the picture path is independent of the rate-change branch)', async () => {
  const { win, playing, animation, root } = page();
  await playing.play();
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2, brightness: 0.2, contrast: 1, saturation: 1.5, hueShift: 0, zoom: 1, offsetX: 0, offsetY: 0 });
  expect(root.style.filter).toBe('brightness(1.2) contrast(1) saturate(1.5) hue-rotate(0rad)');
  expect(playing.playbackRate).toBe(2);
  expect(animation.playbackRate).toBe(2);
  // Playback speed UNCHANGED (2 -> 2): the rate-sync branch is skipped, but
  // the new picture values must still land on the root element.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2, brightness: 0, contrast: 1.2, saturation: 1, hueShift: 0.5, zoom: 1.5, offsetX: 0.2, offsetY: -0.1 });
  expect(root.style.filter).toBe('brightness(1) contrast(1.2) saturate(1) hue-rotate(0.5rad)');
  expect(root.style.transform).toBe('scale(1.5) translate(10vw, -5vh)');
  expect(playing.playbackRate).toBe(2);
  expect(animation.playbackRate).toBe(2);
});

it('runs Date.now, performance.now and timers at the playback speed', () => {
  const { win, clock, wall, date, timeout, interval } = page();
  const start = wall.t;
  clock.t = 100;
  wall.t = start + 100;
  expect(date.now()).toBe(start + 100);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  clock.t = 600;
  wall.t = start + 600;
  // Both clocks continue from where they were, twice as fast.
  expect(clock.now()).toBe(1100);
  expect(date.now()).toBe(start + 1100);

  const tick = vi.fn();
  win.setTimeout(tick, 1000);
  win.setInterval(tick, 50);
  win.setTimeout(tick);
  // Timers ride a page-clock scheduler over the real setTimeout: delays are scaled by
  // the rate (1000→500, interval 50→25 re-armed as a timeout, missing delay→0), and the
  // native interval API is not used directly.
  expect(timeout.mock.calls.map((c) => c[1])).toEqual([500, 25, 0]);
  expect(interval.mock.calls).toEqual([]);

  // Extra handler arguments survive scaling: invoking the scheduler callback the
  // preload registered with the native timer runs the wallpaper callback with them.
  const withArgs = vi.fn();
  win.setTimeout(withArgs, 300, 'a', 42);
  expect(timeout.mock.calls.at(-1)![1]).toBe(150);
  (timeout.mock.calls.at(-1)![0] as () => void)();
  expect(withArgs).toHaveBeenCalledExactlyOnceWith('a', 42);

  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 0.5 });
  wall.t = start + 1600;
  expect(date.now()).toBe(start + 1600);
});

it('setInterval(fn, 0) clamps the interval to 1ms (not 0), NaN included, scaled by rate like any interval', () => {
  const p = page();
  const { win, clock, timeout } = p;
  clock.t = 0;
  const tick = vi.fn();
  // The preload's setInterval wrapper: ms = max(1, Number(delay) || 0), so a
  // 0 (or negative/NaN) delay becomes a 1ms interval duePage — a missing
  // clamp would arm a 0-delay native timeout (busy-spin semantics the
  // native clamp exists to prevent).
  win.setInterval(tick, 0);
  expect(timeout.mock.calls.at(-1)![1]).toBe(1);
  expect(p.latestTimer()![1].delay).toBe(1);
  win.setInterval(tick, -50);
  expect(timeout.mock.calls.at(-1)![1]).toBe(1);
  win.setInterval(tick, Number.NaN);
  expect(timeout.mock.calls.at(-1)![1]).toBe(1);
  // The clamped interval actually fires and re-arms at 1ms (fired at its
  // due time t=1: next due = 2, remaining exactly 1).
  const zeroArmed = [...p.timerHandles.entries()][0]!;
  clock.t = 1;
  p.fireTimerHandle(zeroArmed[0]);
  expect(tick).toHaveBeenCalledTimes(1);
  expect(p.latestTimer()![1].delay).toBe(1);
  // At rate 2 a fresh 0-interval's 1 page-ms due is 0.5 native ms.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.setInterval(tick, 0);
  expect(timeout.mock.calls.at(-1)![1]).toBe(0.5);
});

it('ignores host controls called without the host token (wallpaper self-unpause attempts)', async () => {
  const p = page();
  const { raw, hostToken, animation, playing, root } = p;
  // Raw controls with no/wrong token must not pause; with the token they must.
  (raw.__truongpaper_set_paused as (t: string, p: boolean) => void)(undefined as never, true);
  expect(animation.playState).toBe('running');
  (raw.__truongpaper_set_paused as (t: string, p: boolean) => void)('wrong-token', true);
  expect(animation.playState).toBe('running');
  (raw.__truongpaper_set_paused as (t: string, p: boolean) => void)(hostToken, true);
  expect(animation.playState).toBe('paused');
  (raw.__truongpaper_set_paused as (t: string, p: boolean) => void)(hostToken, false);

  // The same gating covers volume and picture/speed adjustments.
  await playing.play();
  (raw.__truongpaper_set_volume as (t: string, v: number) => void)('wrong-token', 1);
  expect(playing.outputLevel()).toBe(0); // master volume untouched (still 0)
  (raw.__truongpaper_apply_web_adjustments as (t: string, a: Record<string, number>) => void)('wrong-token', { playbackSpeed: 2, brightness: 0.5 });
  expect(playing.playbackRate).toBe(1);
  expect(root.style.filter).toBeUndefined(); // untouched by the blocked call
  (raw.__truongpaper_set_volume as (t: string, v: number) => void)(hostToken, 0.5);
  expect(playing.outputLevel()).toBeCloseTo(0.5);
  (raw.__truongpaper_apply_web_adjustments as (t: string, a: Record<string, number>) => void)(hostToken, { playbackSpeed: 2 });
  expect(playing.playbackRate).toBe(2);
});

it('ignores host controls called with a null token before any host token is set', async () => {
  const { raw, animation, playing } = page(false);
  // Pre-auth the stored token is null: a null-token call must never match it.
  (raw.__truongpaper_set_paused as (t: unknown, p: boolean) => void)(null, true);
  expect(animation.playState).toBe('running');
  (raw.__truongpaper_apply_web_adjustments as (t: unknown, a: Record<string, number>) => void)(null, { playbackSpeed: 2 });
  expect(playing.playbackRate).toBe(1);
  // set_volume is gated the same way: a null token must not raise the
  // (still zero) master volume. Track the media first so its level is synced.
  await playing.play();
  expect(playing.outputLevel()).toBe(0);
  (raw.__truongpaper_set_volume as (t: unknown, v: number) => void)(null, 0.5);
  expect(playing.outputLevel()).toBe(0);
});

it('keeps the reveal animation exempt when animationstart fires at rate 2', () => {
  const { win, fire, idle, animation, reveal } = page();
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(animation.playbackRate).toBe(2);
  expect(reveal.playbackRate).toBe(1);
  animation.playbackRate = 1;
  reveal.playbackRate = 1;
  fire('animationstart', idle);
  expect(animation.playbackRate).toBe(2);
  expect(reveal.playbackRate).toBe(1); // exempt, like in apply_web_adjustments
});

it('freezes timers while paused, clearTimeout/clearInterval prevent firing, intervals re-arm', () => {
  const p = page();
  const { win, clearTimeoutNative } = p;
  const tick = vi.fn();
  win.setTimeout(tick, 1000);
  const first = p.latestTimer()!;
  p.fireTimerHandle(first[0]);
  expect(tick).toHaveBeenCalledTimes(1);

  // Pausing with a pending timer clears its native handle; resuming re-arms a fresh one.
  const tick2 = vi.fn();
  win.setTimeout(tick2, 1000);
  const pending = p.latestTimer()!;
  win.__truongpaper_set_paused(true);
  expect(clearTimeoutNative).toHaveBeenCalledWith(pending[0]);
  expect(p.timerHandles.has(pending[0])).toBe(false);
  expect(tick2).not.toHaveBeenCalled();
  win.__truongpaper_set_paused(false);
  const rearmed = p.latestTimer()!;
  expect(rearmed[0]).not.toBe(pending[0]);
  p.fireTimerHandle(rearmed[0]);
  expect(tick2).toHaveBeenCalledTimes(1);

  // clearTimeout removes the entry: even the stale native callback is dropped.
  const tick3 = vi.fn();
  const id3 = win.setTimeout(tick3, 100);
  const armed3 = p.latestTimer()!;
  const staleCb = armed3[1].cb as () => void;
  win.clearTimeout(id3);
  expect(clearTimeoutNative).toHaveBeenCalledWith(armed3[0]);
  staleCb();
  expect(tick3).not.toHaveBeenCalled();

  // Intervals fire repeatedly, re-arming a new native timeout each time.
  const itick = vi.fn();
  const iid = win.setInterval(itick, 50);
  let ih = p.latestTimer()!;
  p.fireTimerHandle(ih[0]);
  expect(itick).toHaveBeenCalledTimes(1);
  ih = p.latestTimer()!;
  p.fireTimerHandle(ih[0]);
  expect(itick).toHaveBeenCalledTimes(2);
  const staleIntervalCb = ih[1].cb as () => void;
  win.clearInterval(iid);
  staleIntervalCb();
  expect(itick).toHaveBeenCalledTimes(2);
});

it('a stale native timer callback fired after pause does not run the handler while paused', () => {
  const p = page();
  const { win } = p;
  const tick = vi.fn();
  win.setTimeout(tick, 1000);
  const armed = p.latestTimer()!;
  const staleCb = armed[1].cb as () => void;
  // Pause clears the native handle (freezeTimers), but a stale copy of the
  // native callback invoked anyway must be dropped by fireTimer's guard —
  // the entry is still pending (frozen), so membership alone cannot save it.
  win.__truongpaper_set_paused(true);
  expect(p.timerHandles.has(armed[0])).toBe(false); // native handle cleared
  staleCb();
  expect(tick).not.toHaveBeenCalled();
  // And the timer is unharmed: resume re-arms it and it fires exactly once.
  win.__truongpaper_set_paused(false);
  const rearmed = p.latestTimer()!;
  p.fireTimerHandle(rearmed[0]);
  expect(tick).toHaveBeenCalledTimes(1);
});

it('freezes animations and audio contexts created while paused until resume', () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_set_paused(true);
  const element = new p.FakeElement();
  const anim = element.animate();
  expect(anim.playState).toBe('paused');
  const Ctx = (win as unknown as { AudioContext: new () => InstanceType<typeof p.FakeAudioContext> }).AudioContext;
  const ctx = new Ctx();
  expect(ctx.suspendCalls).toBe(1);
  expect(ctx.state).toBe('suspended');
  win.__truongpaper_set_paused(false);
  expect(anim.playState).toBe('running');
  expect(ctx.resumeCalls).toBe(1);
  expect(ctx.state).toBe('running');
  // Never-connected twin: a context created while RUNNING through the
  // wrapped constructor (tracked at construction) but NEVER connected to
  // a destination is still reached by the pause sweep — left running it
  // would advance its clock and sound the moment the page connects it
  // mid-pause. The sweep suspends it; the thaw resumes exactly it.
  const lone = new Ctx();
  expect(lone.state).toBe('running');
  expect(lone.suspendCalls).toBe(0);
  win.__truongpaper_set_paused(true);
  expect(lone.suspendCalls).toBe(1);
  expect(lone.state).toBe('suspended');
  win.__truongpaper_set_paused(false);
  expect(lone.resumeCalls).toBe(1);
  expect(lone.state).toBe('running');
});

it('a page ctx.resume() while host-paused is a prototype-wrapped no-op until the thaw', async () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_set_paused(true);
  const Ctx = (win as unknown as { AudioContext: new () => InstanceType<typeof p.FakeAudioContext> }).AudioContext;
  const ctx = new Ctx();
  expect(ctx.state).toBe('suspended'); // born-paused suspension
  expect(ctx.resumeCalls).toBe(0);
  // The page tries to start its context mid-pause: the WRAPPED prototype
  // resume resolves without calling native (an instance-field resume
  // would shadow the wrap and start it — the hole this pins).
  await ctx.resume();
  expect(ctx.resumeCalls).toBe(0);
  expect(ctx.state).toBe('suspended');
  // The thaw resumes it exactly once, through the same prototype path.
  win.__truongpaper_set_paused(false);
  expect(ctx.resumeCalls).toBe(1);
  expect(ctx.state).toBe('running');
});

it('a PAGE suspend() during the host pause (through the PROTOTYPE wrap) stays suspended at thaw; host suspends still resume', async () => {
  const p = page();
  const { win } = p;
  type CtxCtor = new () => InstanceType<typeof p.FakeAudioContext>;
  const Ctx = (win as unknown as { AudioContext: CtxCtor }).AudioContext;
  // The wrap EXECUTES on the prototype: suspend is the wrapped prototype
  // method (marked), never an own instance field the page could shadow.
  const protoSuspend = p.FakeAudioContext.prototype.suspend as unknown as { __truongpaperWrapped?: boolean };
  expect(protoSuspend.__truongpaperWrapped).toBe(true);
  const pageSuspended = new Ctx();
  expect(Object.hasOwn(pageSuspended, 'suspend')).toBe(false);
  const control = new Ctx();
  expect(control.state).toBe('running');
  // Host pause: the sweep host-suspends both (through the wrap, counted
  // natively on the prototype).
  win.__truongpaper_set_paused(true);
  expect(pageSuspended.suspendCalls).toBe(1);
  expect(control.suspendCalls).toBe(1);
  expect(pageSuspended.state).toBe('suspended');
  expect(control.state).toBe('suspended');
  // The PAGE suspends its own context DURING the pause: the prototype
  // wrap records the page intent (native call still executes).
  await pageSuspended.suspend();
  expect(pageSuspended.suspendCalls).toBe(2);
  expect(pageSuspended.state).toBe('suspended');
  // Thaw: the host resumes ONLY its own suspend (control); the
  // page-suspended context is skipped and stays suspended until the page
  // resumes it itself.
  win.__truongpaper_set_paused(false);
  expect(control.resumeCalls).toBe(1);
  expect(control.state).toBe('running');
  expect(pageSuspended.resumeCalls).toBe(0);
  expect(pageSuspended.state).toBe('suspended');
  // The page can still resume its own context after the thaw.
  await pageSuspended.resume();
  expect(pageSuspended.resumeCalls).toBe(1);
  expect(pageSuspended.state).toBe('running');
});

it('suspend-then-resume sequencing WITHIN one pause: last page intent wins at thaw (resume joins host set; suspend after resume stays suspended)', async () => {
  const p = page();
  const { win } = p;
  type CtxCtor = new () => InstanceType<typeof p.FakeAudioContext>;
  const Ctx = (win as unknown as { AudioContext: CtxCtor }).AudioContext;
  const suspendThenResume = new Ctx();
  const resumeThenSuspend = new Ctx();
  const control = new Ctx();
  win.__truongpaper_set_paused(true);
  for (const ctx of [suspendThenResume, resumeThenSuspend, control]) {
    expect(ctx.suspendCalls).toBe(1); // host sweep suspend
    expect(ctx.state).toBe('suspended');
  }
  // Sequence A: page suspend(), THEN page resume() — both mid-pause. The
  // resume is a deferred intent: no native resume now (still suspended
  // mid-pause), the page record clears, and the context joins the set
  // the thaw resumes.
  await suspendThenResume.suspend();
  expect(suspendThenResume.suspendCalls).toBe(2);
  await suspendThenResume.resume();
  expect(suspendThenResume.resumeCalls).toBe(0); // not sounded mid-pause
  expect(suspendThenResume.state).toBe('suspended');
  // Sequence B: page resume(), THEN page suspend() — the suspend is the
  // LAST intent, recorded after the resume cleared any page record.
  await resumeThenSuspend.resume();
  expect(resumeThenSuspend.resumeCalls).toBe(0);
  await resumeThenSuspend.suspend();
  expect(resumeThenSuspend.suspendCalls).toBe(2);
  // Thaw: exactly the contexts whose last intent was resume (A + control,
  // each resumed exactly once) restart; B stays suspended on its own
  // page suspend.
  win.__truongpaper_set_paused(false);
  expect(suspendThenResume.resumeCalls).toBe(1);
  expect(suspendThenResume.state).toBe('running');
  expect(control.resumeCalls).toBe(1);
  expect(control.state).toBe('running');
  expect(resumeThenSuspend.resumeCalls).toBe(0);
  expect(resumeThenSuspend.state).toBe('suspended');
});

it('AudioContext wrapper forwards new.target to subclasses and throws TypeError without new', () => {
  const p = page();
  const { win } = p;
  type CtxCtor = abstract new () => InstanceType<typeof p.FakeAudioContext>;
  const Ctx = win.AudioContext as unknown as CtxCtor;
  // Calling the wrapped constructor as a plain function is a TypeError, like
  // the native constructor — never a silently constructed context. (The
  // error is minted in the vm sandbox realm, so pin by name/message rather
  // than instanceof the test realm's TypeError.)
  let thrown: unknown;
  try { (Ctx as unknown as () => unknown)(); } catch (e) { thrown = e; }
  expect((thrown as Error).name).toBe('TypeError');
  expect((thrown as Error).message).toMatch(/AudioContext constructor requires 'new'/);
  class SubCtx extends Ctx {
    marker() { return 'sub'; }
  }
  win.__truongpaper_set_paused(true);
  const ctx = new SubCtx();
  // Reflect.construct(Ctor, args, new.target): the instance carries the
  // SUBCLASS prototype (and its methods), not a plain Ctor instance.
  expect(ctx).toBeInstanceOf(SubCtx);
  expect(ctx).toBeInstanceOf(p.FakeAudioContext);
  expect(ctx.marker()).toBe('sub');
  // …and the created-while-paused suspension still applies through the subclass.
  expect(ctx.suspendCalls).toBe(1);
  expect(ctx.state).toBe('suspended');
  win.__truongpaper_set_paused(false);
  expect(ctx.resumeCalls).toBe(1);
  expect(ctx.state).toBe('running');
});

it('AudioContext wrapper forwards ALL constructor arguments verbatim (options object identity preserved)', () => {
  const p = page();
  const { win } = p;
  type CtxCtor = new (...args: unknown[]) => InstanceType<typeof p.FakeAudioContext>;
  const Ctx = win.AudioContext as unknown as CtxCtor;
  const options = { latencyHint: 'interactive', sampleRate: 48000 };
  // Direct construction: the exact options OBJECT reaches the native
  // constructor (identity, not a copy/clone or a dropped argument).
  const direct = new Ctx(options);
  expect(direct.receivedArgs).toHaveLength(1);
  expect(direct.receivedArgs[0]).toBe(options);
  // No-arg construction forwards zero arguments.
  const bare = new Ctx();
  expect(bare.receivedArgs).toEqual([]);
  // Multi-arg forwarding through a SUBCLASS: every argument arrives in
  // order, by identity (the wrapper is a generic Reflect.construct forward,
  // not a single-options-parameter shim).
  class SubCtx extends Ctx {}
  const extra = { marker: 'second-arg' };
  const sub = new SubCtx(options, extra);
  expect(sub).toBeInstanceOf(SubCtx);
  expect(sub.receivedArgs).toHaveLength(2);
  expect(sub.receivedArgs[0]).toBe(options);
  expect(sub.receivedArgs[1]).toBe(extra);
});

it('webkitAudioContext wrapper forwards new.target to subclasses and throws TypeError without new', () => {
  const p = page(true, { withWebkitAudioContext: true });
  const { win } = p;
  type CtxCtor = abstract new () => InstanceType<typeof p.FakeWebkitAudioContext>;
  const WK = (win as unknown as { webkitAudioContext: CtxCtor }).webkitAudioContext;
  expect(WK).toBeTruthy();
  // Plain call without `new` is a TypeError, like the native constructor
  // (the standard-name wrapper test above pins the same for AudioContext;
  // the vendor name goes through the same loop in the preload).
  let thrown: unknown;
  try { (WK as unknown as () => unknown)(); } catch (e) { thrown = e; }
  expect((thrown as Error).name).toBe('TypeError');
  expect((thrown as Error).message).toMatch(/AudioContext constructor requires 'new'/);
  class SubWK extends WK {
    marker() { return 'webkit-sub'; }
  }
  win.__truongpaper_set_paused(true);
  const ctx = new SubWK();
  // Subclass prototype/methods survive Reflect.construct(new.target)…
  expect(ctx).toBeInstanceOf(SubWK);
  expect(ctx).toBeInstanceOf(p.FakeWebkitAudioContext);
  expect(ctx).toBeInstanceOf(p.FakeAudioContext);
  expect(ctx.marker()).toBe('webkit-sub');
  // …and the created-while-paused suspension applies through the subclass.
  expect(ctx.suspendCalls).toBe(1);
  expect(ctx.state).toBe('suspended');
  win.__truongpaper_set_paused(false);
  expect(ctx.resumeCalls).toBe(1);
  expect(ctx.state).toBe('running');
  // Multi-arg forwarding through the VENDOR name too (mirroring the standard
  // AudioContext pin): every constructor argument arrives verbatim, by
  // identity — the wrapper is a generic Reflect.construct forward over both
  // names, not a single-options-parameter shim on either.
  const wkOptions = { latencyHint: 'interactive' };
  const wkExtra = { marker: 'webkit-second-arg' };
  const subMulti = new (SubWK as unknown as new (...args: unknown[]) => InstanceType<typeof SubWK>)(wkOptions, wkExtra);
  expect(subMulti).toBeInstanceOf(SubWK);
  expect(subMulti.receivedArgs).toHaveLength(2);
  expect(subMulti.receivedArgs[0]).toBe(wkOptions);
  expect(subMulti.receivedArgs[1]).toBe(wkExtra);
});

it('a context BORN suspended (state !== running at construction) while paused is neither suspended nor resumed by the host', () => {
  const p = page(true, { audioContextState: 'suspended' });
  const { win } = p;
  win.__truongpaper_set_paused(true);
  const Ctx = (win as unknown as { AudioContext: new () => InstanceType<typeof p.FakeAudioContext> }).AudioContext;
  const ctx = new Ctx();
  expect(ctx.state).toBe('suspended');
  // Born-suspended: the wrapper only suspends contexts that START running
  // (ctx.state === 'running'), so this one is not its to suspend…
  expect(ctx.suspendCalls).toBe(0);
  win.__truongpaper_set_paused(false);
  // …and resume only replays contexts the host itself suspended: a
  // born-suspended context must NOT get a host resume() call (its suspended
  // state is the page/autoplay-policy's business, not the host's pause).
  expect(ctx.resumeCalls).toBe(0);
  expect(ctx.state).toBe('suspended');
});

it('a context the PAGE suspended before the host pause is not resumed by the host (only host-suspended contexts replay)', () => {
  const p = page();
  const { win, AudioNode } = p;
  type CtxCtor = new () => InstanceType<typeof p.FakeAudioContext>;
  const Ctx = (win as unknown as { AudioContext: CtxCtor }).AudioContext;
  win.__truongpaper_set_volume(0.5);
  // Both contexts CONNECT (master created → both are in the host's live set,
  // so the pause sweep reaches both): the only difference is who suspended
  // which. A sweep/resume that replays every suspended live context would
  // wrongly resume the page-suspended one.
  const pageSuspended = new Ctx();
  new AudioNode(pageSuspended).connect(pageSuspended.destination);
  const control = new Ctx();
  new AudioNode(control).connect(control.destination);
  expect(pageSuspended.state).toBe('running');
  expect(control.state).toBe('running');
  // The PAGE suspends its own context while the host is running (autoplay
  // policy / page logic), then clear the spies so only HOST calls count.
  return pageSuspended.suspend().then(() => {
    expect(pageSuspended.state).toBe('suspended');
    pageSuspended.suspendCalls = 0;
    pageSuspended.resumeCalls = 0;
    control.suspendCalls = 0;
    control.resumeCalls = 0;
    // Host pause: the sweep suspends only RUNNING live contexts — the
    // control (host-suspended now), not the already-page-suspended one.
    win.__truongpaper_set_paused(true);
    expect(control.suspendCalls).toBe(1);
    expect(pageSuspended.suspendCalls).toBe(0);
    // Host resume: only the host-suspended control is resumed; the
    // page-suspended context stays suspended (its state is the page's
    // business, exactly like the born-suspended case above).
    win.__truongpaper_set_paused(false);
    expect(control.resumeCalls).toBe(1);
    expect(control.state).toBe('running');
    expect(pageSuspended.resumeCalls).toBe(0);
    expect(pageSuspended.state).toBe('suspended');
  });
});

it('suspends contexts that connect while paused, bypasses offline rendering, dedupes master gain', () => {
  const { win, AudioNode } = page();
  let gainCreations = 0;
  const master = { gain: { value: 1 } };
  const context = {
    destination: {},
    state: 'running',
    createGain: () => { gainCreations += 1; return master; },
    addEventListener: vi.fn(),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  win.__truongpaper_set_volume(0.5);
  win.__truongpaper_set_paused(true);
  const node = new AudioNode(context);
  node.connect(context.destination);
  expect(master.gain.value).toBe(0);
  expect(context.suspend).toHaveBeenCalledTimes(1);
  win.__truongpaper_set_paused(false);
  expect(context.resume).toHaveBeenCalledTimes(1);
  expect(master.gain.value).toBe(0.5);
  // A second node on the same context reuses the one master gain node.
  // Round-28 #6: clear the connect spies first so the asserts below pin
  // the SECOND node's connect specifically — the bare
  // toHaveBeenCalledWith(master) was already satisfied by node1's
  // connect, so a mutant routing node2 straight to the destination
  // (or re-connecting master→destination) passed. Now: exactly one
  // fresh native connect, to the EXISTING master, received on node2.
  AudioNode.nativeConnect.mockClear();
  AudioNode.connectReceivers.length = 0;
  const node2 = new AudioNode(context);
  node2.connect(context.destination);
  expect(gainCreations).toBe(1);
  expect(AudioNode.nativeConnect).toHaveBeenCalledTimes(1);
  expect(AudioNode.nativeConnect).toHaveBeenCalledWith(master);
  expect(AudioNode.connectReceivers).toEqual([node2]);
  // Offline rendering bypasses master routing entirely.
  const offline = {
    destination: {},
    state: 'running',
    startRendering: vi.fn(),
    createGain: vi.fn(() => master),
    addEventListener: vi.fn(),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  const offlineNode = new AudioNode(offline);
  expect(offlineNode.connect(offline.destination)).toBe(offline.destination);
  expect(offline.createGain).not.toHaveBeenCalled();
  expect(AudioNode.nativeConnect).toHaveBeenLastCalledWith(offline.destination);
});

it('freezes performance.now and Date.now during pause and resumes from the same offset (no jump)', () => {
  const { win, clock, wall, date } = page();
  const start = wall.t;
  clock.t = 100;
  wall.t = start + 100;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  clock.t = 600;
  wall.t = start + 600;
  expect(clock.now()).toBe(1100);
  expect(date.now()).toBe(start + 1100);
  // Pause, then let both real clocks run far ahead: the page clocks freeze.
  win.__truongpaper_set_paused(true);
  clock.t = 1600;
  wall.t = start + 1600;
  expect(clock.now()).toBe(1100);
  expect(date.now()).toBe(start + 1100);
  // Resume and advance a little: both clocks continue from the frozen
  // values at the scaled rate — the paused stretch is not replayed.
  win.__truongpaper_set_paused(false);
  clock.t = 1700;
  wall.t = start + 1700;
  expect(clock.now()).toBe(1300);
  expect(date.now()).toBe(start + 1300);
});

it('round-25: document.timeline.currentTime reads through the scaled, frozen page clock', () => {
  const p = page();
  const { win, clock } = p;
  const timeline = p.document.timeline as { currentTime: number | null };
  clock.t = 100;
  expect(timeline.currentTime).toBe(100);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  clock.t = 600;
  // Scaled: native 600 reads as page time 1100 (twin of the performance.now pin).
  expect(timeline.currentTime).toBe(1100);
  expect(clock.now()).toBe(1100);
  // Frozen while paused even as the native timeline advances far ahead.
  win.__truongpaper_set_paused(true);
  clock.t = 1600;
  expect(timeline.currentTime).toBe(1100);
  // Thaw resumes from the frozen offset at the scaled rate (no jump).
  win.__truongpaper_set_paused(false);
  clock.t = 1700;
  expect(timeline.currentTime).toBe(1300);
});

it('routes new Date() and Event.timeStamp through the scaled, frozen page clock', () => {
  const p = page(true, { realDate: true, withEvent: true });
  const { win, clock, wall } = p;
  const WinDate = (win as unknown as { Date: (new (...args: never[]) => Date) & { now: () => number } }).Date;
  const start = wall.t;
  clock.t = 100;
  wall.t = start + 100;
  // No-argument construction joins the page clock; explicit args stay native.
  expect(new WinDate().getTime()).toBe(start + 100);
  expect(WinDate.now()).toBe(start + 100);
  expect(new WinDate(0 as never).getTime()).toBe(0);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  clock.t = 600;
  wall.t = start + 600;
  expect(new WinDate().getTime()).toBe(start + 1100);
  // An event stamped at raw performance time 600 reads as page time 1100.
  const ev = new p.FakeEventClass!('ping', clock.t);
  expect(ev.timeStamp).toBe(1100);
  // While paused both the Date clock and event stamps freeze.
  win.__truongpaper_set_paused(true);
  clock.t = 1600;
  wall.t = start + 1600;
  expect(new WinDate().getTime()).toBe(start + 1100);
  expect(new p.FakeEventClass!('ping', clock.t).timeStamp).toBe(1100);
  win.__truongpaper_set_paused(false);
  clock.t = 1700;
  wall.t = start + 1700;
  expect(new WinDate().getTime()).toBe(start + 1300);
});

it('defines host controls non-writable/non-configurable and locks the first host token (raw window)', () => {
  const p = page(false, { rawWindow: true });
  const rawWin = p.win as unknown as Record<string, unknown>;
  for (const name of ['__truongpaper_set_paused', '__truongpaper_set_volume', '__truongpaper_apply_web_adjustments', '__truongpaper_set_host_token']) {
    const desc = Object.getOwnPropertyDescriptor(rawWin, name);
    expect(desc, name).toBeTruthy();
    expect(desc!.writable, name).toBe(false);
    expect(desc!.configurable, name).toBe(false);
  }
  // Assignment cannot replace a control (strict-mode TypeError on a
  // non-writable property), and the original still governs.
  const original = rawWin.__truongpaper_set_paused;
  expect(() => { rawWin.__truongpaper_set_paused = () => {}; }).toThrow(TypeError);
  expect(rawWin.__truongpaper_set_paused).toBe(original);
  // First token wins: a second set_host_token is ignored, so controls
  // authenticate only with the first token.
  (rawWin.__truongpaper_set_host_token as (t: string) => void)('first-token');
  (rawWin.__truongpaper_set_host_token as (t: string) => void)('second-token');
  const { raw, animation } = p;
  (raw.__truongpaper_set_paused as (t: string, paused: boolean) => void)('second-token', true);
  expect(animation.playState).toBe('running');
  (raw.__truongpaper_set_paused as (t: string, paused: boolean) => void)('first-token', true);
  expect(animation.playState).toBe('paused');
  (raw.__truongpaper_set_paused as (t: string, paused: boolean) => void)('first-token', false);
  expect(animation.playState).toBe('running');
});

it('re-arms a pending timer with the exact remaining delay after pausing at nonzero elapsed', () => {
  const p = page();
  const { win, clock, clearTimeoutNative } = p;
  const tick = vi.fn();
  clock.t = 0;
  win.setTimeout(tick, 1000);
  const armed = p.latestTimer()!;
  expect(armed[1].delay).toBe(1000);
  // 400ms elapse, then pause: the native handle is cancelled, and time
  // spent paused does not consume the timer.
  clock.t = 400;
  win.__truongpaper_set_paused(true);
  expect(clearTimeoutNative).toHaveBeenCalledWith(armed[0]);
  clock.t = 900;
  win.__truongpaper_set_paused(false);
  const rearmed = p.latestTimer()!;
  expect(rearmed[0]).not.toBe(armed[0]);
  expect(rearmed[1].delay).toBe(600);
  p.fireTimerHandle(rearmed[0]);
  expect(tick).toHaveBeenCalledTimes(1);
});

it('fires a timer created while paused after resume with its remaining delay', () => {
  const p = page();
  const { win, clock, timeout } = p;
  clock.t = 0;
  win.__truongpaper_set_paused(true);
  const tick = vi.fn();
  win.setTimeout(tick, 800);
  // No native timer is armed while paused.
  expect(p.timerHandles.size).toBe(0);
  clock.t = 5000;
  win.__truongpaper_set_paused(false);
  const rearmed = p.latestTimer()!;
  expect(rearmed[1].delay).toBe(800);
  expect(timeout.mock.calls.at(-1)![1]).toBe(800);
  p.fireTimerHandle(rearmed[0]);
  expect(tick).toHaveBeenCalledTimes(1);
});

it('timers created while paused and cleared before resume are not resurrected by thaw (clearTimer null-handle path)', () => {
  const p = page();
  const { win, timeout, clearTimeoutNative, clearIntervalNative } = p;
  win.__truongpaper_set_paused(true);
  const tick = vi.fn();
  const tickInterval = vi.fn();
  const id = win.setTimeout(tick, 800);
  const iid = win.setInterval(tickInterval, 100);
  // Created while paused: entries exist with null handles, nothing armed.
  expect(p.timerHandles.size).toBe(0);
  const nativeCallsBefore = timeout.mock.calls.length;
  const timeoutClearsBefore = clearTimeoutNative.mock.calls.length;
  const intervalClearsBefore = clearIntervalNative.mock.calls.length;
  // Clearing a null-handle entry must simply delete it (no native clear
  // call is possible — there is no handle), for both timeout and interval.
  // Round-23 #98 filter fix: assert NO native clear call AT ALL arose
  // from those clears (any handle, including a null one) — filtering
  // only on the page-facing ids would miss clearTimeout(null).
  win.clearTimeout(id);
  win.clearInterval(iid);
  expect(clearTimeoutNative.mock.calls.slice(timeoutClearsBefore)).toEqual([]);
  expect(clearIntervalNative.mock.calls.slice(intervalClearsBefore)).toEqual([]);
  expect(clearTimeoutNative.mock.calls.filter(([h]) => h == null)).toEqual([]);
  expect(clearIntervalNative.mock.calls.filter(([h]) => h == null)).toEqual([]);
  win.__truongpaper_set_paused(false);
  // Thaw iterates the pending map: cleared entries are gone, so nothing is
  // re-armed (no new native timer) and the handlers can never fire.
  expect(timeout.mock.calls.length).toBe(nativeCallsBefore);
  expect(p.timerHandles.size).toBe(0);
  expect(tick).not.toHaveBeenCalled();
  expect(tickInterval).not.toHaveBeenCalled();
});

it('re-arms pending timers at the new rate when playback speed changes', () => {
  const p = page();
  const { win, clock, clearTimeoutNative } = p;
  const tick = vi.fn();
  clock.t = 0;
  win.setTimeout(tick, 1000);
  const armed = p.latestTimer()!;
  expect(armed[1].delay).toBe(1000);
  clock.t = 200;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  // The old native handle (armed for the old rate) is cancelled and the
  // remaining 800 page-ms are re-armed at the new rate: exactly 400.
  expect(clearTimeoutNative).toHaveBeenCalledWith(armed[0]);
  const rearmed = p.latestTimer()!;
  expect(rearmed[0]).not.toBe(armed[0]);
  expect(rearmed[1].delay).toBe(400);
  p.fireTimerHandle(rearmed[0]);
  expect(tick).toHaveBeenCalledTimes(1);
});

it('draws a frame requested while paused once playback resumes', () => {
  const { win, frame } = page();
  const draw = vi.fn();
  win.__truongpaper_set_paused(true);
  win.requestAnimationFrame(draw);
  frame(100);
  expect(draw).not.toHaveBeenCalled();
  win.__truongpaper_set_paused(false);
  frame(200);
  expect(draw).toHaveBeenCalledExactlyOnceWith(200);
});

it('a self-re-requesting rAF loop keeps looping across pause/resume and stops only on cancel', () => {
  const { win, frame } = page();
  const times: number[] = [];
  let loopId = 0;
  const loop = (time: number) => {
    times.push(time);
    loopId = win.requestAnimationFrame(loop);
  };
  win.requestAnimationFrame(loop);
  frame(100);
  expect(times).toEqual([100]); // delivered once, re-requested itself
  // Pause: the pending native frame is cancelled and the loop does NOT run
  // (and therefore cannot re-request) while paused — across frame pumps.
  win.__truongpaper_set_paused(true);
  frame(200);
  frame(300);
  expect(times).toEqual([100]);
  // Resume: the queued frame is re-scheduled, delivers, and the loop's own
  // re-request keeps the chain alive across subsequent frames (a resume
  // that dropped the queued frame, or a pause that deleted the frames map,
  // would stop the loop permanently at [100]).
  win.__truongpaper_set_paused(false);
  frame(400);
  expect(times).toEqual([100, 400]);
  frame(500);
  expect(times).toEqual([100, 400, 500]);
  // Cancelling the loop's latest id stops the chain for good.
  win.cancelAnimationFrame(loopId);
  frame(600);
  expect(times).toEqual([100, 400, 500]);
});

it('a native frame callback queued pre-pause and delivered while paused is dropped by the schedule guard, then delivers once on resume', () => {
  const p = page();
  const { win, frame } = p;
  const draw = vi.fn();
  win.requestAnimationFrame(draw);
  // Capture the NATIVE callback before pause cancels its handle (pause
  // removes it from the pending map, so frame() alone could never deliver
  // this stale copy — exactly the race the schedule guard exists for).
  const nativeCb = [...p.pendingFrames.values()][0] as (time: number) => void;
  expect(typeof nativeCb).toBe('function');
  win.__truongpaper_set_paused(true);
  nativeCb(100); // stale delivery while paused
  expect(draw).not.toHaveBeenCalled();
  // The guard leaves the frame queued (paused short-circuits the delete):
  // resume re-schedules it and it delivers exactly once.
  win.__truongpaper_set_paused(false);
  frame(200);
  expect(draw).toHaveBeenCalledExactlyOnceWith(200);
});

it('honours WAAPI ids: an animation created with the reveal id stays exempt while paused', () => {
  const { win, FakeElement } = page();
  win.__truongpaper_set_paused(true);
  const element = new FakeElement();
  const revealAnim = element.animate(undefined, { id: 'truongpaper-reveal' });
  const other = element.animate(undefined, { id: 'my-anim' });
  const plain = element.animate();
  expect(revealAnim.id).toBe('truongpaper-reveal');
  expect(revealAnim.playState).toBe('running');
  expect(other.id).toBe('my-anim');
  expect(other.playState).toBe('paused');
  expect(plain.playState).toBe('paused');
  // Resume plays the frozen WAAPI animations back; the reveal never stopped.
  win.__truongpaper_set_paused(false);
  expect(other.playState).toBe('running');
  expect(plain.playState).toBe('running');
  expect(revealAnim.playState).toBe('running');
});

it('exempts a reveal-id animation created while paused at a nonzero rate, while other new animations freeze at that rate', () => {
  const { win, FakeElement } = page();
  // Nonzero (2x) rate first, then pause, THEN create: the reveal exemption
  // and the new rate must both apply at creation time, not just to
  // animations that already existed when the rate changed.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  const element = new FakeElement();
  const revealAnim = element.animate(undefined, { id: 'truongpaper-reveal' });
  const other = element.animate(undefined, { id: 'my-anim' });
  expect(revealAnim.id).toBe('truongpaper-reveal');
  expect(revealAnim.playState).toBe('running'); // exempt even at rate 2
  expect(revealAnim.playbackRate).toBe(1); // reveal keeps its own rate
  expect(other.playState).toBe('paused');
  expect(other.playbackRate).toBe(2); // frozen at the current scaled rate
  win.__truongpaper_set_paused(false);
  expect(other.playState).toBe('running');
  expect(other.playbackRate).toBe(2);
  expect(revealAnim.playState).toBe('running');
  expect(revealAnim.playbackRate).toBe(1);
});

it('calls interval handlers with window as this and re-arms even when the handler throws', () => {
  const p = page();
  const { win } = p;
  let thisValue: unknown;
  let calls = 0;
  const handler = vi.fn(function (this: unknown) {
    thisValue = this;
    calls += 1;
    if (calls === 1) throw new Error('boom');
  });
  win.setInterval(handler as () => void, 50);
  const first = p.latestTimer()!;
  expect(() => p.fireTimerHandle(first[0])).toThrow('boom');
  expect(thisValue).toBe(win);
  expect(handler).toHaveBeenCalledTimes(1);
  // The throw did not kill the interval: a fresh native handle is armed and
  // the next firing reaches the handler again.
  const rearmed = p.latestTimer()!;
  expect(rearmed[0]).not.toBe(first[0]);
  p.fireTimerHandle(rearmed[0]);
  expect(handler).toHaveBeenCalledTimes(2);
  expect(thisValue).toBe(win);
});

it('an interval that clears ITSELF mid-handler is not re-armed (self-clear)', () => {
  const p = page();
  const { win } = p;
  const tick = vi.fn();
  let selfId = 0;
  const handler = () => {
    tick();
    win.clearInterval(selfId);
  };
  selfId = win.setInterval(handler, 50);
  const armed = p.latestTimer()!;
  p.fireTimerHandle(armed[0]);
  expect(tick).toHaveBeenCalledTimes(1);
  // Self-clear deleted the entry during the handler: fireTimer's finally
  // must NOT re-arm it (a re-arm-unconditional bug would keep it firing).
  expect(p.timerHandles.size).toBe(0);
  // Even a stale copy of the native callback delivered afterwards is dropped
  // (the entry is gone from pendingTimers, not merely disarmed).
  const staleCb = armed[1].cb as () => void;
  staleCb();
  expect(tick).toHaveBeenCalledTimes(1);
  expect(p.timerHandles.size).toBe(0);
});

it('an interval whose handler PAUSES the host mid-handler does not re-arm until thaw', () => {
  const p = page();
  const { win } = p;
  const tick = vi.fn();
  win.setInterval(() => {
    tick();
    // Pause from inside the handler (as a host-driven state change racing
    // the tick would): the finally re-arm must respect the paused guard.
    win.__truongpaper_set_paused(true);
  }, 50);
  const armed = p.latestTimer()!;
  p.fireTimerHandle(armed[0]);
  expect(tick).toHaveBeenCalledTimes(1);
  // Paused mid-handler: nothing is armed natively (scheduleTimer's paused
  // guard held), and the entry survives pending for the thaw.
  expect(p.timerHandles.size).toBe(0);
  win.__truongpaper_set_paused(false);
  const thawed = p.latestTimer()!;
  expect(thawed[0]).not.toBe(armed[0]);
  p.fireTimerHandle(thawed[0]);
  expect(tick).toHaveBeenCalledTimes(2);
  // That second firing paused again mid-handler: disarmed once more.
  expect(p.timerHandles.size).toBe(0);
  win.__truongpaper_set_paused(false);
});

it('an interval whose handler CHANGES RATE mid-handler rearms at the new rate and cancels the mid-handler arm', () => {
  const p = page();
  const { win, clock, clearTimeoutNative } = p;
  const tick = vi.fn();
  let midHandlerHandle: number | undefined;
  clock.t = 0;
  win.setInterval(() => {
    tick();
    win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
    // The rate-change branch re-armed this entry mid-handler: capture that
    // native handle before fireTimer's finally gets to it.
    // (On later firings the rate is already 2, so no mid-handler arm exists
    // to capture — optional chain.)
    midHandlerHandle = p.latestTimer()?.[0];
  }, 1000);
  const armed = p.latestTimer()!;
  expect(armed[1].delay).toBe(1000);
  clock.t = 900;
  p.fireTimerHandle(armed[0]);
  expect(tick).toHaveBeenCalledTimes(1);
  expect(midHandlerHandle).toBeDefined();
  // fireTimer's finally cancelled the stale mid-handler handle (it would
  // otherwise double-fire/fire at the wrong schedule), then re-armed:
  // duePage advanced to 2000 (900+1000 vs 1000+1000), remaining page-ms
  // 1100 at the NEW rate 2 = exactly 550 native ms on a FRESH handle.
  expect(clearTimeoutNative).toHaveBeenCalledWith(midHandlerHandle);
  expect(p.timerHandles.has(midHandlerHandle!)).toBe(false);
  const rearmed = p.latestTimer()!;
  expect(rearmed[0]).not.toBe(midHandlerHandle);
  expect(rearmed[1].delay).toBe(550);
  p.fireTimerHandle(rearmed[0]);
  expect(tick).toHaveBeenCalledTimes(2);
});

it('media pause/ended events clean up tracking, and ended media is not replayed on resume', async () => {
  const p = page();
  const { win, playing } = p;
  // An element NOT in the sandbox querySelectorAll set, so activeMedia
  // membership is observable through volume syncs (syncMedia only touches
  // active media plus the document set).
  const MediaCtor = playing.constructor as unknown as new () => typeof playing;
  const extra = new MediaCtor();
  await extra.play(); // tracked by the preload wrapper (master volume still 0)
  win.__truongpaper_set_volume(0.5);
  expect(extra.outputLevel()).toBeCloseTo(0.5);
  // 'ended' event: cleanup removes it from the active set — a later volume
  // change must not sync it any more (outputLevel stays at the old sync).
  extra.ended = true;
  extra.paused = true;
  extra.dispatchEvent(new Event('ended'));
  win.__truongpaper_set_volume(0.25);
  expect(extra.outputLevel()).toBeCloseTo(0.5);
  // Replay tracks it again; a 'pause' event cleans it up the same way.
  extra.ended = false;
  await extra.play();
  expect(extra.outputLevel()).toBeCloseTo(0.25);
  extra.paused = true;
  extra.dispatchEvent(new Event('pause'));
  win.__truongpaper_set_volume(0.75);
  expect(extra.outputLevel()).toBeCloseTo(0.25);
  // Ended media is never replayed by a host pause/resume cycle.
  extra.ended = true;
  win.__truongpaper_set_paused(true);
  win.__truongpaper_set_paused(false);
  expect(extra.paused).toBe(true);
  expect(extra.ended).toBe(true);
  // Same for a document-set medium that was playing when it ended.
  await playing.play();
  expect(playing.paused).toBe(false);
  playing.ended = true;
  playing.paused = true;
  playing.dispatchEvent(new Event('ended'));
  win.__truongpaper_set_paused(true);
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(true); // not replayed
});

it('a rejected native play() removes the element from the active-media set', async () => {
  const p = page();
  const { win } = p;
  // An element NOT in the sandbox querySelectorAll set, so activeMedia
  // membership is observable through volume syncs (as in the ended test).
  const MediaCtor = p.playing.constructor as unknown as new () => typeof p.playing;
  const extra = new MediaCtor();
  win.__truongpaper_set_volume(0.5);
  extra.failPlay = true; // native play rejects and leaves it paused
  await expect(extra.play()).rejects.toThrow('play() was rejected');
  expect(extra.paused).toBe(true);
  expect(extra.outputLevel()).toBeCloseTo(0.5); // synced when tracked at play() entry
  // The rejection cleanup removed it from activeMedia: a later volume
  // change must not sync it any more (outputLevel stays at the old sync).
  win.__truongpaper_set_volume(0.25);
  expect(extra.outputLevel()).toBeCloseTo(0.5);
});

it('round-31 #27: a SYNCHRONOUSLY throwing native play() at thaw is caught per-element (thaw continues, intent dropped)', async () => {
  const p = page();
  const { win, playing } = p;
  // An element NOT in the sandbox querySelectorAll set (like the
  // rejected-play pin above), so activeMedia membership is observable
  // through volume syncs — the document-set fixture would be re-synced
  // by the document sweep regardless of activeMedia.
  const MediaCtor = p.playing.constructor as unknown as new () => typeof p.playing;
  const extra = new MediaCtor();
  await extra.play();
  await playing.play();
  expect(extra.paused).toBe(false);
  expect(playing.paused).toBe(false);
  win.__truongpaper_set_paused(true);
  expect(extra.paused).toBe(true);
  expect(playing.paused).toBe(true);
  // extra's native play will now throw SYNCHRONOUSLY at the thaw (the
  // async-rejection path above cannot reach the thaw loop's try/catch —
  // `element.play()?.catch(...)` never sees a synchronous throw).
  extra.failPlaySync = true;
  expect(() => win.__truongpaper_set_paused(false)).not.toThrow();
  expect(extra.paused).toBe(true); // sync throw: never started
  expect(playing.paused).toBe(false); // control still resumed: the throw did not abort the loop
  // The thrower's intent was dropped (clearDeferredPlay in the catch,
  // which also removes a paused element from activeMedia): a later
  // volume sweep no longer syncs it.
  const levelBefore = extra.outputLevel();
  win.__truongpaper_set_volume(0.25);
  expect(extra.outputLevel()).toBe(levelBefore);
  expect(playing.outputLevel()).toBeCloseTo(0.25);
  // And a direct page play() surfaces the synchronous throw verbatim
  // (an async fake would turn this into a rejection instead).
  expect(() => extra.play()).toThrow('threw synchronously');
});

it('resume skips media that ended WHILE paused (the !ended guard, isolated)', async () => {
  const { win, playing, idle } = page();
  await playing.play();
  await idle.play();
  expect(playing.paused).toBe(false);
  expect(idle.paused).toBe(false);
  // Host pause captures BOTH into the deferred-resume set…
  win.__truongpaper_set_paused(true);
  expect(playing.paused).toBe(true);
  expect(idle.paused).toBe(true);
  // …then `playing` ends WHILE paused (no 'ended' event dispatched, so no
  // listener cleanup can explain the outcome — only the resume-time guard).
  playing.ended = true;
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(true); // ended: not replayed
  expect(idle.paused).toBe(false); // control: still replayed
});

it('shadow-tree media: play inside a shadow root pauses and rate-syncs (attachShadow wrap, MutationObserver scan, composedPath)', () => {
  const p = page();
  const { win, idle, playing } = p;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  // (a) attachShadow wrap: a root created AFTER the preload ran is wired
  // directly; a play dispatched through it (target retargeted to the host,
  // real element only in composedPath) pauses + rate-syncs the media.
  const host = new p.FakeElement();
  const shadow = host.attachShadow({ mode: 'open' });
  expect(host.shadowRoot).toBe(shadow);
  idle.paused = false;
  shadow.dispatch('play', { target: host, composedPath: () => [idle, shadow, host] });
  expect(idle.paused).toBe(true);
  expect(idle.playbackRate).toBe(2);
  // (b) MutationObserver scan: the preload observed the document element for
  // added nodes; a host carrying an open shadowRoot in addedNodes gets wired.
  expect(p.mutationObservers).toHaveLength(1);
  expect(p.mutationObservers[0].observe).toHaveBeenCalledWith(p.root, { childList: true, subtree: true });
  const host2 = new p.FakeElement();
  const shadow2 = new p.FakeShadowRoot();
  host2.shadowRoot = shadow2;
  playing.paused = false;
  p.mutationObservers[0].cb([{ addedNodes: [host2] }]);
  shadow2.dispatch('play', { target: host2, composedPath: () => [playing, shadow2, host2] });
  expect(playing.paused).toBe(true);
  expect(playing.playbackRate).toBe(2);
  // (c) Document-level composedPath: fire() with a path whose target is the
  // retargeted host still finds and pauses/syncs the in-shadow media.
  idle.paused = false;
  idle.playbackRate = 1;
  p.fire('play', host, [idle, shadow, host]);
  expect(idle.paused).toBe(true);
  expect(idle.playbackRate).toBe(2);
  // (d) Nested shadow roots: a host INSIDE the outer tree gets its own root
  // (attachShadow inside a shadow host). Its play — dispatched through the
  // inner root with the full composed path — pauses and rate-syncs.
  const innerHost = new p.FakeElement();
  shadow.elements.push(innerHost);
  const innerShadow = innerHost.attachShadow({ mode: 'open' });
  idle.paused = false;
  idle.playbackRate = 1;
  innerShadow.dispatch('play', { target: innerHost, composedPath: () => [idle, innerShadow, innerHost, shadow, host] });
  expect(idle.paused).toBe(true);
  expect(idle.playbackRate).toBe(2);
  // (e) Insertion observation inside a WIRED root: the preload observes
  // wired roots too (a document observer cannot see into them), so a host
  // inserted into the outer tree carrying a pre-existing (unwrapped) root
  // gets scanned and wired when the observer callback fires for it.
  expect(p.mutationObservers[0].observe).toHaveBeenCalledWith(shadow, { childList: true, subtree: true });
  expect(p.mutationObservers[0].observe).toHaveBeenCalledWith(innerShadow, { childList: true, subtree: true });
  const lateHost = new p.FakeElement();
  const lateShadow = new p.FakeShadowRoot();
  lateHost.shadowRoot = lateShadow; // pre-existing root: attachShadow wrap never saw it
  shadow.elements.push(lateHost);
  playing.paused = false;
  playing.playbackRate = 1;
  p.mutationObservers[0].cb([{ addedNodes: [lateHost] }]);
  lateShadow.dispatch('play', { target: lateHost, composedPath: () => [playing, lateShadow, lateHost, shadow, host] });
  expect(playing.paused).toBe(true);
  expect(playing.playbackRate).toBe(2);
  win.__truongpaper_set_paused(false);
});

it('round-28 #2: onPlay rate-sync isolated — a fresh element\'s play dispatch syncs the rate with NO playbackRate poke', async () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_set_paused(true);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  // A FRESH, never-tracked element at its constructor-default native
  // rate 1. The shadow legs above poke `playbackRate = 1` before
  // dispatching — while paused at host rate 2 that assignment runs
  // through the preload's rate-setter TRAP, which re-syncs to 2 before
  // the play event ever fires, so those legs pass with onPlay's
  // syncRate deleted. Here NOTHING assigns playbackRate: the pre-dispatch
  // assert proves the native rate is still the untouched default, so
  // rate 2 after dispatch can only come from onPlay alone.
  const fresh = new p.Media();
  expect(fresh.playbackRate).toBe(1);
  fresh.paused = false; // the browser starting it natively (autoplay)
  p.fire('play', fresh);
  expect(fresh.paused).toBe(true); // onPlay re-paused it while host-paused
  expect(fresh.playbackRate).toBe(2); // onPlay syncRate applied the host rate
  // The onPlay track also recorded the deferred intent: thaw replays it.
  win.__truongpaper_set_paused(false);
  expect(fresh.paused).toBe(false);
});

it('shadow-tree animationstart/transitionrun dispatch pauses shadow animations while paused and rate-syncs them otherwise', () => {
  const p = page();
  const { win } = p;
  const host = new p.FakeElement();
  const shadow = host.attachShadow({ mode: 'open' });
  // Round-29 #17: the shadow-root listeners are registered in CAPTURE
  // phase — FakeShadowRoot records the capture flag per handler (and its
  // removeEventListener honors it), so a non-capture registration (which
  // would not fire for non-bubbling shadow-tree starts in a real engine)
  // fails here even though direct dispatch below would still reach it.
  expect(shadow.handlers.get('animationstart')).toHaveLength(1);
  expect(shadow.handlers.get('animationstart')![0].capture).toBe(true);
  expect(shadow.handlers.get('transitionrun')).toHaveLength(1);
  expect(shadow.handlers.get('transitionrun')![0].capture).toBe(true);
  const shadowAnim = {
    id: 'shadow-anim',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  shadow.animations.push(shadowAnim);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(shadowAnim.playbackRate).toBe(2); // collected for rate sync
  win.__truongpaper_set_paused(true);
  expect(shadowAnim.playState).toBe('paused');
  // A NEW shadow animation starts (CSS-driven) while paused: reset it to
  // running as the browser would on animationstart, then dispatch the
  // event THROUGH THE SHADOW ROOT — the root's own listener must sweep
  // and re-pause it (document listeners cannot see shadow-tree starts).
  shadowAnim.playState = 'running';
  shadow.dispatch('animationstart', { target: host, composedPath: () => [host, shadow] });
  expect(shadowAnim.playState).toBe('paused');
  expect(shadowAnim.playbackRate).toBe(2);
  shadowAnim.playState = 'running';
  shadow.dispatch('transitionrun', { target: host, composedPath: () => [host, shadow] });
  expect(shadowAnim.playState).toBe('paused');
  // Resume replays it; then, NOT paused at rate 2, a dispatched start
  // rate-syncs a reset animation without pausing it.
  win.__truongpaper_set_paused(false);
  expect(shadowAnim.playState).toBe('running');
  shadowAnim.playbackRate = 1;
  shadow.dispatch('animationstart', { target: host, composedPath: () => [host, shadow] });
  expect(shadowAnim.playbackRate).toBe(2);
  expect(shadowAnim.playState).toBe('running');
});

it('shadow-tree media pause/rate/volume sweeps reach only ACTIVE (play-tracked) shadow media', async () => {
  const p = page();
  const { win } = p;
  const host = new p.FakeElement();
  const shadow = host.attachShadow({ mode: 'open' });
  const MediaCtor = p.playing.constructor as unknown as new () => typeof p.playing;
  const tracked = new MediaCtor();
  const untracked = new MediaCtor();
  // Tracked: a play dispatched through the shadow root (onPlay) puts it in
  // the active set. Untracked: raw autoplay inside the shadow tree that
  // never dispatched a play — it is in neither activeMedia nor the
  // document querySelectorAll set this harness returns.
  tracked.paused = false;
  shadow.dispatch('play', { target: host, composedPath: () => [tracked, shadow, host] });
  untracked.paused = false;
  // Volume sweep syncs only the active element.
  win.__truongpaper_set_volume(0.5);
  expect(tracked.outputLevel()).toBeCloseTo(0.5);
  expect(untracked.outputLevel()).toBe(1);
  // Rate sync likewise: active only.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(tracked.playbackRate).toBe(2);
  expect(untracked.playbackRate).toBe(1);
  // Pause sweep: the active shadow medium pauses…
  win.__truongpaper_set_paused(true);
  expect(tracked.paused).toBe(true);
  // …the untracked one escapes (documented active-only reach): untouched.
  expect(untracked.paused).toBe(false);
  // Resume replays only the tracked medium (from playingMedia).
  win.__truongpaper_set_paused(false);
  expect(tracked.paused).toBe(false);
  expect(untracked.paused).toBe(false);
});

it('observer records WITH target: target scans wire shadow roots + sync subframes, and prune-drain resets a deferred play via the drained record target', async () => {
  const p = page();
  const { win, idle, playing } = p;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  // (a) SHADOW TARGET scan: a record whose TARGET is a host with a
  // pre-existing unwired shadow root and EMPTY addedNodes (declarative
  // shadowrootmode attach: no insertion record under the host). Only the
  // per-record target scan can wire it — addedNodes-only scanning (the
  // older records at :2904) would miss it entirely.
  const declHost = new p.FakeElement();
  const declShadow = new p.FakeShadowRoot(declHost);
  declHost.shadowRoot = declShadow;
  p.mutationObservers[0].cb([{ target: declHost, addedNodes: [] }]);
  expect(declShadow.handlers.get('play')).toHaveLength(1);
  expect(p.mutationObservers[0].observe).toHaveBeenCalledWith(declShadow, { childList: true, subtree: true });
  idle.paused = false;
  declShadow.dispatch('play', { target: declHost, composedPath: () => [idle, declShadow, declHost] });
  expect(idle.paused).toBe(true);
  expect(idle.playbackRate).toBe(2);
  // (b) SUBFRAME TARGET scan: a record whose target SUBTREE carries an
  // iframe (addedNodes empty): syncInsertedSubframes(record.target) must
  // find and sync it (paused state + load handler applied).
  const container = new p.FakeElement();
  const frame = p.makeIframe();
  container.children.push(frame);
  expect(frame.state!.paused).toBeUndefined();
  p.mutationObservers[0].cb([{ target: container, addedNodes: [] }]);
  expect(frame.state!.paused).toBe(true);
  expect(frame.loadHandlerCount()).toBe(1);
  // (c) PRUNE-DRAIN reset: queue a record (target = idle media, added =
  // a <source> node) into the observer's pending records, then trigger a
  // prune via an empty callback. The drain runs the source-reset leg on
  // the QUEUED record's target: idle's deferred play (suppressed while
  // paused) is discarded — while the control's deferred play replays.
  await idle.play(); // suppressed + deferred while paused
  await playing.play();
  expect(idle.paused).toBe(true);
  const sourceNode = new p.FakeSourceElement();
  const takeBefore = p.mutationObservers[0].takeRecords.mock.calls.length;
  p.mutationObservers[0].queuedRecords.push({ target: idle, addedNodes: [sourceNode], removedNodes: [] });
  p.mutationObservers[0].cb([]);
  expect(p.mutationObservers[0].takeRecords.mock.calls.length).toBeGreaterThan(takeBefore);
  expect(p.mutationObservers[0].queuedRecords).toHaveLength(0); // drained, not discarded silently
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // drain reset won: NOT replayed
  expect(playing.paused).toBe(false); // control replayed
});

it('round-34: processSourceResetRecords marks AFTER its legs — a record whose leg THROWS is reprocessed on redelivery', async () => {
  const p = page();
  const { win, idle, playing } = p;
  win.__truongpaper_set_paused(true);
  await idle.play(); // suppressed + deferred while paused
  await playing.play(); // control
  expect(idle.paused).toBe(true);
  const sourceNode = new p.FakeSourceElement();
  // A record whose addedNodes leg throws on FIRST delivery (the
  // processSourceResetRecords iteration), healed for the redelivery.
  // The record is marked processed only AFTER its legs complete, so
  // the healed redelivery of the SAME record object must re-run the
  // <source>-reset leg and discard idle's deferred play; a
  // mark-before-legs mutant would skip it and replay at thaw.
  let throwOnce = true;
  const record: { target: typeof idle; removedNodes: unknown[] } = { target: idle, removedNodes: [] };
  Object.defineProperty(record, 'addedNodes', {
    get() {
      if (throwOnce) { throwOnce = false; throw new Error('addedNodes boom'); }
      return [sourceNode];
    },
  });
  p.mutationObservers[0].cb([record] as never);
  // First delivery: the leg threw (swallowed by the callback's guard)
  // BEFORE any marking/discarding — the deferred play is intact.
  expect(idle.paused).toBe(true);
  expect(throwOnce).toBe(false); // the throw really fired
  // Redeliver the identical object, healed: unmarked → reprocessed.
  p.mutationObservers[0].cb([record] as never);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed: redelivery's leg discarded it
  expect(playing.paused).toBe(false); // control replayed
});

it('prunes a shadow root when its host disconnects, and rewires it when the host is removed and reinserted', () => {
  const p = page();
  const { win } = p;
  const host = new p.FakeElement();
  const shadow = host.attachShadow({ mode: 'open' });
  // Harness pin: the fake root carries its host back-reference, which is
  // what lets the preload's pruneDisconnectedShadowRoots execute at all.
  expect(shadow.host).toBe(host);
  expect(host.isConnected).toBe(true);
  const shadowAnim = {
    id: 'shadow-anim',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  shadow.animations.push(shadowAnim);
  // Insertion scan (marks host+root scanned, wires/observes the root).
  p.mutationObservers[0].cb([{ addedNodes: [host] }]);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(shadowAnim.playbackRate).toBe(2); // collected while connected
  const takeRecordsCallsBefore = p.mutationObservers[0].takeRecords.mock.calls.length;
  // REMOVE the host from the document: the observer callback prunes first,
  // draining queued records via takeRecords.
  host.isConnected = false;
  p.mutationObservers[0].cb([]);
  expect(p.mutationObservers[0].takeRecords.mock.calls.length).toBeGreaterThan(takeRecordsCallsBefore);
  // Pruned: no longer walked for rate sync or the pause sweep.
  shadowAnim.playbackRate = 1;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
  expect(shadowAnim.playbackRate).toBe(1);
  shadowAnim.playState = 'running';
  win.__truongpaper_set_paused(true);
  expect(shadowAnim.playState).toBe('running');
  win.__truongpaper_set_paused(false);
  // REINSERT the same host (SPA remove/reinsert of a live subtree): the
  // insertion scan must REWIRE its root so its animations are collected
  // again — a pruned-forever root would silently stop being frozen/synced
  // even though the content is back on screen and live.
  host.isConnected = true;
  shadowAnim.playbackRate = 1;
  p.mutationObservers[0].cb([{ addedNodes: [host] }]);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(shadowAnim.playbackRate).toBe(2);
});

it('prune REMOVES a shadow root\'s listeners (dispatch through a pruned root is inert) and rewire restores exactly one set', () => {
  const p = page();
  const { win, idle } = p;
  const host = new p.FakeElement();
  const shadow = host.attachShadow({ mode: 'open' });
  p.mutationObservers[0].cb([{ addedNodes: [host] }]);
  win.__truongpaper_set_paused(true);
  // Wired: exactly one handler per type, and a play dispatched through the
  // root drives the preload (pauses the playing media while host-paused).
  expect(shadow.handlers.get('play')).toHaveLength(1);
  expect(shadow.handlers.get('animationstart')).toHaveLength(1);
  // The fake now honors the CAPTURE FLAG like a real EventTarget: the
  // preload wires with capture=true, so a wrong-flag removal (false, or
  // {capture:false}) must FAIL — the listener stays. (A flag-blind fake
  // would silently accept it and hide a wrong-flag prune in the preload.)
  const wiredPlay = shadow.handlers.get('play')![0];
  expect(wiredPlay.capture).toBe(true);
  shadow.removeEventListener('play', wiredPlay.handler, false);
  shadow.removeEventListener('play', wiredPlay.handler, { capture: false });
  expect(shadow.handlers.get('play')).toHaveLength(1);
  idle.paused = false;
  shadow.dispatch('play', { target: host, composedPath: () => [idle, shadow, host] });
  expect(idle.paused).toBe(true);
  // Disconnect + prune: the preload removes its stable handler refs from
  // the root (the fake now implements removeEventListener for real).
  host.isConnected = false;
  p.mutationObservers[0].cb([]);
  expect(shadow.handlers.get('play') ?? []).toHaveLength(0);
  expect(shadow.handlers.get('animationstart') ?? []).toHaveLength(0);
  expect(shadow.handlers.get('transitionrun') ?? []).toHaveLength(0);
  // Dispatching through the pruned root must NOT reach the preload: a
  // root the page keeps alive cannot keep driving handlers after prune.
  idle.paused = false;
  shadow.dispatch('play', { target: host, composedPath: () => [idle, shadow, host] });
  expect(idle.paused).toBe(false);
  // Reinsert + rewire: exactly one fresh handler set (no stacking), and
  // dispatch drives the preload again.
  host.isConnected = true;
  p.mutationObservers[0].cb([{ addedNodes: [host] }]);
  expect(shadow.handlers.get('play')).toHaveLength(1);
  expect(shadow.handlers.get('animationstart')).toHaveLength(1);
  idle.paused = false;
  shadow.dispatch('play', { target: host, composedPath: () => [idle, shadow, host] });
  expect(idle.paused).toBe(true);
  win.__truongpaper_set_paused(false);
});

it('prune climbs parentNode/host backlinks: disconnecting only the INNER host unmarks its ancestors so reinsertion through them rewires it', () => {
  const p = page();
  const { win } = p;
  const asNode = (o: object) => o as unknown as Record<string, unknown>;
  // ancestor -> outerHost -> outerShadow -> innerHost -> innerShadow,
  // with the parentNode/host backlinks a real document carries (the prune's
  // ancestor climb follows innerHost.parentNode (the outer shadow root),
  // hops that root to its .host (outerHost), then outerHost.parentNode
  // (ancestor) — deleting every scan mark on the way).
  const ancestor = new p.FakeElement();
  const outerHost = new p.FakeElement();
  const outerShadow = new p.FakeShadowRoot(outerHost);
  outerHost.shadowRoot = outerShadow;
  const innerHost = new p.FakeElement();
  const innerShadow = new p.FakeShadowRoot(innerHost);
  innerHost.shadowRoot = innerShadow;
  const innerAnim = {
    id: 'inner-anim',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  innerShadow.animations.push(innerAnim);
  const outerAnim = {
    id: 'outer-anim',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  outerShadow.animations.push(outerAnim);
  ancestor.children.push(outerHost);
  asNode(outerHost).parentNode = ancestor;
  outerShadow.elements.push(innerHost);
  asNode(innerHost).parentNode = outerShadow;
  asNode(outerShadow).parentNode = null; // hop to .host instead
  // Insert the whole subtree through the ancestor: recursive scan marks
  // every node and wires both roots.
  p.mutationObservers[0].cb([{ addedNodes: [ancestor] }]);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(innerAnim.playbackRate).toBe(2);
  // Disconnect ONLY the inner host (outer tree stays connected): its root
  // prunes; the outer root stays wired.
  innerHost.isConnected = false;
  p.mutationObservers[0].cb([]);
  innerAnim.playbackRate = 1;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
  expect(innerAnim.playbackRate).toBe(1); // pruned: no longer walked
  // The OUTER root is untouched by the inner-only disconnect: still wired
  // (handler present) and still walked for rate sync. (Previously this
  // was only a comment — a prune that unwired the whole tree would pass.)
  expect(outerAnim.playbackRate).toBe(3);
  expect(outerShadow.handlers.get('play')).toHaveLength(1);
  expect(innerShadow.handlers.get('play') ?? []).toHaveLength(0);
  // REINSERT through the ANCESTOR (not the inner host directly): the scan
  // must descend ancestor -> outerHost -> outerShadow -> innerHost and
  // rewire the inner root. That descent only happens if the prune unmarked
  // every ancestor via the parentNode/host climb — a marked ancestor
  // would skip its whole subtree.
  const observeInnerBefore = p.mutationObservers[0].observe.mock.calls.filter(([target]) => target === innerShadow).length;
  innerHost.isConnected = true;
  p.mutationObservers[0].cb([{ addedNodes: [ancestor] }]);
  expect(p.mutationObservers[0].observe.mock.calls.filter(([target]) => target === innerShadow).length).toBe(observeInnerBefore + 1);
  innerAnim.playbackRate = 1;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(innerAnim.playbackRate).toBe(2); // rewired through the ancestor climb
});

it('nested prune + reinsert: disconnecting the OUTER host prunes inner roots too, and reinsertion redescends to rewire them', () => {
  const p = page();
  const { win } = p;
  // Pre-existing nested structure inserted at once (neither root wrapped):
  // outer host -> outer shadow root -> inner host (element of the outer
  // root) -> inner shadow root carrying an animation.
  const outerHost = new p.FakeElement();
  const outerShadow = new p.FakeShadowRoot(outerHost);
  outerHost.shadowRoot = outerShadow;
  const innerHost = new p.FakeElement();
  outerShadow.elements.push(innerHost);
  const innerShadow = new p.FakeShadowRoot(innerHost);
  innerHost.shadowRoot = innerShadow;
  const innerAnim = {
    id: 'inner-anim',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  innerShadow.animations.push(innerAnim);
  const outerAnim = {
    id: 'outer-anim',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  outerShadow.animations.push(outerAnim);
  p.mutationObservers[0].cb([{ addedNodes: [outerHost] }]);
  // Both roots wired + observed by the recursive scan.
  expect(p.mutationObservers[0].observe).toHaveBeenCalledWith(outerShadow, { childList: true, subtree: true });
  expect(p.mutationObservers[0].observe).toHaveBeenCalledWith(innerShadow, { childList: true, subtree: true });
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(innerAnim.playbackRate).toBe(2);
  expect(outerAnim.playbackRate).toBe(2);
  // REMOVE the whole subtree: in a real document both hosts' isConnected
  // flip (the inner host lives in the detached outer tree), so the prune
  // must drop BOTH roots — a prune that only checks the outer root would
  // leave the inner animation walked (rate-synced/frozen) forever.
  outerHost.isConnected = false;
  innerHost.isConnected = false;
  p.mutationObservers[0].cb([]);
  innerAnim.playbackRate = 1;
  outerAnim.playbackRate = 1;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
  expect(innerAnim.playbackRate).toBe(1); // pruned: no longer walked
  expect(outerAnim.playbackRate).toBe(1);
  innerAnim.playState = 'running';
  win.__truongpaper_set_paused(true);
  expect(innerAnim.playState).toBe('running'); // pruned: not frozen either
  win.__truongpaper_set_paused(false);
  // REINSERT the subtree: the scan must REDESCEND into the outer root and
  // rewire the inner root again (its host's scan mark may survive — the
  // shadow check runs before the scanned-skip), or the inner animation
  // would silently stop being frozen/synced while back on screen.
  const observeInnerBefore = p.mutationObservers[0].observe.mock.calls.filter(([target]) => target === innerShadow).length;
  outerHost.isConnected = true;
  innerHost.isConnected = true;
  p.mutationObservers[0].cb([{ addedNodes: [outerHost] }]);
  expect(p.mutationObservers[0].observe.mock.calls.filter(([target]) => target === innerShadow).length).toBe(observeInnerBefore + 1);
  innerAnim.playbackRate = 1;
  outerAnim.playbackRate = 1;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(innerAnim.playbackRate).toBe(2); // redescended + re-synced
  expect(outerAnim.playbackRate).toBe(2);
  innerAnim.playState = 'running';
  win.__truongpaper_set_paused(true);
  expect(innerAnim.playState).toBe('paused'); // frozen again after rewire
  win.__truongpaper_set_paused(false);
  expect(innerAnim.playState).toBe('running');
});

it('prune drains queued observer records THROUGH the scan and unobserves pruned roots (queue drained, not discarded)', () => {
  const p = page();
  const { win } = p;
  const observer = p.mutationObservers[0];
  // Host A wired, then disconnected: its root must be pruned AND unobserved
  // on the shared observer (unobserve execution, not just feature-detect).
  const hostA = new p.FakeElement();
  const shadowA = hostA.attachShadow({ mode: 'open' });
  p.mutationObservers[0].cb([{ addedNodes: [hostA] }]);
  expect(observer.observe).toHaveBeenCalledWith(shadowA, { childList: true, subtree: true });
  // Host B is inserted but its record is still QUEUED in the observer (not
  // yet delivered) when host A disconnects and the next callback prunes:
  // the prune must drain that queued record THROUGH the scan so host B's
  // pre-existing root still gets wired — discarding takeRecords() output
  // would lose host B forever (no later record announces it).
  const hostB = new p.FakeElement();
  const shadowB = new p.FakeShadowRoot(hostB);
  hostB.shadowRoot = shadowB;
  const animB = {
    id: 'anim-b',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  shadowB.animations.push(animB);
  observer.queuedRecords.push({ addedNodes: [hostB] });
  hostA.isConnected = false;
  p.mutationObservers[0].cb([]);
  // Unobserve executed for the pruned root A (exactly that root).
  expect(observer.unobserve).toHaveBeenCalledTimes(1);
  expect(observer.unobserve).toHaveBeenCalledWith(shadowA);
  // The queued record was drained (queue empty — takeRecords spliced it)…
  expect(observer.queuedRecords).toEqual([]);
  // …and scanned through: host B's root was wired + observed by the drain.
  expect(observer.observe).toHaveBeenCalledWith(shadowB, { childList: true, subtree: true });
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(animB.playbackRate).toBe(2); // wired via the drain, so it syncs
  // Host B was NOT pruned by the drain-triggering pass (still connected):
  // a later pause still freezes its animation.
  win.__truongpaper_set_paused(true);
  expect(animB.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
});

it('round-41 #50: prune with a THROWING host.isConnected — the bad root skips only itself; later roots are still pruned/collected in the same sweep', () => {
  const p = page();
  const { win } = p;
  const makeAnim = (id: string) => ({
    id,
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  });
  // Three wired roots in insertion order: BAD (throwing isConnected),
  // LATER (disconnected — must still be PRUNED past the bad throw),
  // GOOD (connected — must still be collected/synced).
  const badHost = new p.FakeElement();
  const badShadow = badHost.attachShadow({ mode: 'open' });
  const badAnim = makeAnim('anim-bad41');
  badShadow.animations.push(badAnim);
  const laterHost = new p.FakeElement();
  const laterShadow = laterHost.attachShadow({ mode: 'open' });
  const laterAnim = makeAnim('anim-later41');
  laterShadow.animations.push(laterAnim);
  const goodHost = new p.FakeElement();
  const goodShadow = goodHost.attachShadow({ mode: 'open' });
  const goodAnim = makeAnim('anim-good41');
  goodShadow.animations.push(goodAnim);
  // Poison BAD's isConnected (getter throws); disconnect LATER.
  Object.defineProperty(badHost, 'isConnected', {
    configurable: true,
    get: () => { throw new Error('host isConnected getter exploded41'); },
  });
  laterHost.isConnected = false;
  // The rate sweep collects animations — its prune pass runs first.
  // The throwing read must not escape nor abort the sweep.
  expect(() => win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 })).not.toThrow();
  expect(laterAnim.playbackRate).toBe(1); // PRUNED despite the earlier bad root's throw
  expect(goodAnim.playbackRate).toBe(2); // CONTINUED: later roots still collected
  expect(badAnim.playbackRate).toBe(2); // bad root skipped by PRUNE only — still wired/walked
  // Heal BAD to connected: it stays wired and freezes on pause; the
  // pruned LATER root stays unwalked.
  Object.defineProperty(badHost, 'isConnected', { configurable: true, writable: true, value: true });
  win.__truongpaper_set_paused(true);
  expect(badAnim.playState).toBe('paused');
  expect(goodAnim.playState).toBe('paused');
  expect(laterAnim.playState).toBe('running'); // pruned: not frozen
  win.__truongpaper_set_paused(false);
});

it('wires shadow roots that already existed before the preload ran (initial scan)', () => {
  const p = page(true, { withPreExistingShadow: true });
  const { win, idle } = p;
  expect(p.preHost).toBeTruthy();
  expect(p.preShadow).toBeTruthy();
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  // No attachShadow wrap and no insertion ever fired for this root: only the
  // preload's initial documentElement scan could have wired it. A play
  // through it must pause and rate-sync like any wired root.
  idle.paused = false;
  p.preShadow!.dispatch('play', { target: p.preHost, composedPath: () => [idle, p.preShadow, p.preHost] });
  expect(idle.paused).toBe(true);
  expect(idle.playbackRate).toBe(2);
  win.__truongpaper_set_paused(false);
});

it('closed shadow roots: host.shadowRoot stays null, and only wrap-created roots wire', () => {
  // Fixture semantics first: attachShadow honors mode — a closed root is
  // returned to its creator but never exposed on the host.
  const p = page(true, { withPreExistingClosedShadow: true });
  const { win, idle } = p;
  expect(p.preHost).toBeTruthy();
  expect(p.preHost!.shadowRoot).toBeNull();
  expect(p.preShadow).toBeTruthy();
  expect(p.preShadow!.host).toBe(p.preHost);
  win.__truongpaper_set_paused(true);
  // A PRE-EXISTING closed root is unreachable: the initial scan walks
  // host.shadowRoot (null), so nothing wired it — a play inside it
  // escapes (the documented residual for closed roots no script holds).
  expect(p.preShadow!.handlers.get('play') ?? []).toHaveLength(0);
  idle.paused = false;
  p.preShadow!.dispatch('play', { target: p.preHost, composedPath: () => [idle, p.preShadow, p.preHost] });
  expect(idle.paused).toBe(false);
  // A closed root created AFTER the preload through the attachShadow
  // wrap IS wired (the page itself hands the root to the wrap): its play
  // handler re-pauses like any wired root, even though host.shadowRoot
  // still reads null.
  const host = new p.FakeElement();
  const closed = host.attachShadow({ mode: 'closed' });
  expect(host.shadowRoot).toBeNull();
  expect(closed.host).toBe(host);
  expect(closed.handlers.get('play') ?? []).not.toHaveLength(0);
  idle.paused = false;
  closed.dispatch('play', { target: host, composedPath: () => [idle, closed, host] });
  expect(idle.paused).toBe(true);
  // Animation COLLECTION reaches the wired closed root too (its
  // getAnimations walk): rate syncs and the pause sweep freezes its
  // animations exactly like an open root's — closed only hides the root
  // from host.shadowRoot, not from the wrap that wired it.
  const closedAnim = {
    id: 'closed-anim',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  closed.animations.push(closedAnim);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(closedAnim.playbackRate).toBe(2);
  win.__truongpaper_set_paused(false);
  expect(closedAnim.playState).toBe('running');
  win.__truongpaper_set_paused(true);
  expect(closedAnim.playState).toBe('paused');
  // PRUNE on disconnect: the host's isConnected is the only reachability
  // signal a closed root has (via the recorded wiredShadowHosts map).
  // Once disconnected, the next collection prunes the root — listeners
  // removed, observer unobserved — and its animations stop being walked.
  host.isConnected = false;
  closedAnim.playState = 'running';
  closedAnim.playbackRate = 1;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
  expect(closedAnim.playbackRate).toBe(1); // pruned: no longer walked
  expect(p.mutationObservers[0].unobserve).toHaveBeenCalledWith(closed);
  expect(closed.handlers.get('play') ?? []).toHaveLength(0);
  win.__truongpaper_set_paused(false);
  closedAnim.playState = 'running';
  win.__truongpaper_set_paused(true);
  expect(closedAnim.playState).toBe('running'); // pruned: not frozen either
  win.__truongpaper_set_paused(false);
  // Open mode still exposes the root on the host.
  const openHost = new p.FakeElement();
  const open = openHost.attachShadow({ mode: 'open' });
  expect(openHost.shadowRoot).toBe(open);
  win.__truongpaper_set_paused(false);
});

it('iframe insertion/load sync: the RETAINED load handler re-applies paused/volume/adjustments to a navigated frame (volume/adjustments propagation)', () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_set_paused(true);
  win.__truongpaper_set_volume(0.4);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2, brightness: 0.5 });
  const frame = p.makeIframe();
  p.documentIframes.push(frame);
  // Starts EMPTY: no host state applied, no load handler registered yet.
  expect(frame.state).toEqual({ paused: undefined, volume: undefined, adjustments: undefined });
  expect(frame.loadHandlerCount()).toBe(0);
  // Insertion (observer addedNodes): sync registers the load handler AND
  // applies current host state immediately.
  p.mutationObservers[0].cb([{ addedNodes: [frame] }]);
  expect(frame.loadHandlerCount()).toBe(1);
  expect(frame.state?.paused).toBe(true);
  expect(frame.state?.volume).toBe(0.4);
  expect(frame.state?.adjustments).toMatchObject({ playbackSpeed: 2, brightness: 0.5 });
  const firstWindow = frame.contentWindow;
  expect(firstWindow.__truongpaper_set_paused as ReturnType<typeof vi.fn>).toHaveBeenCalledWith('test-host-token', true);
  expect(firstWindow.__truongpaper_set_volume as ReturnType<typeof vi.fn>).toHaveBeenCalledWith('test-host-token', 0.4);
  // Volume/adjustments PROPAGATION to an already-synced frame (continuous,
  // not insertion-only):
  win.__truongpaper_set_volume(0.9);
  expect(frame.state?.volume).toBe(0.9);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
  expect(frame.state?.adjustments).toMatchObject({ playbackSpeed: 3 });
  // NAVIGATION: a fresh contentWindow starts at the frame defaults
  // (empty); firing the RETAINED load handler re-syncs the CURRENT host
  // state onto it — without re-registering anything.
  const freshWindow = frame.replaceContentWindow();
  expect(frame.state).toEqual({ paused: undefined, volume: undefined, adjustments: undefined });
  frame.fireLoad();
  expect(frame.state?.paused).toBe(true);
  expect(frame.state?.volume).toBe(0.9);
  expect(frame.state?.adjustments).toMatchObject({ playbackSpeed: 3 });
  expect(freshWindow.__truongpaper_set_paused as ReturnType<typeof vi.fn>).toHaveBeenCalledWith('test-host-token', true);
  expect(freshWindow.__truongpaper_set_volume as ReturnType<typeof vi.fn>).toHaveBeenCalledWith('test-host-token', 0.9);
  expect(freshWindow.__truongpaper_apply_web_adjustments as ReturnType<typeof vi.fn>).toHaveBeenCalledWith('test-host-token', expect.objectContaining({ playbackSpeed: 3 }));
  win.__truongpaper_set_paused(false);
});

it('round-41 #51: subframe sync mark-removal retry — a THROWING load-listener install drops the synced mark so the next sync retries the install', () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_set_paused(true);
  win.__truongpaper_set_volume(0.4);
  const frame = p.makeIframe();
  p.documentIframes.push(frame);
  // First install attempt THROWS (removed immediately after).
  frame.addEventListener.mockImplementationOnce(() => { throw new Error('load listener install exploded41'); });
  p.mutationObservers[0].cb([{ addedNodes: [frame] }]);
  // Install failed: NO load handler retained... but the immediate
  // state apply still ran (it is not gated on the install).
  expect(frame.loadHandlerCount()).toBe(0);
  expect(frame.state?.paused).toBe(true);
  expect(frame.state?.volume).toBe(0.4);
  // The mark was REMOVED (not latched): the next sync of the same
  // frame RETRIES the install instead of early-returning behind it.
  p.mutationObservers[0].cb([{ addedNodes: [frame] }]);
  expect(frame.loadHandlerCount()).toBe(1);
  // And the retained handler now re-syncs a navigated frame.
  const freshWindow = frame.replaceContentWindow();
  expect(frame.state).toEqual({ paused: undefined, volume: undefined, adjustments: undefined });
  frame.fireLoad();
  expect(frame.state?.paused).toBe(true);
  expect(frame.state?.volume).toBe(0.4);
  expect(freshWindow.__truongpaper_set_volume as ReturnType<typeof vi.fn>).toHaveBeenCalledWith('test-host-token', 0.4);
  win.__truongpaper_set_paused(false);
});

it('preload registers its document play/animationstart/transitionrun listeners in CAPTURE phase', () => {
  const p = page();
  // The fake records the capture flag per registration: the preload must
  // listen in capture phase so a page handler cannot stopPropagation the
  // event before the host pause sweep sees it. A flag-blind fake (the
  // previous harness) accepted bubble registrations indistinguishable.
  for (const type of ['play', 'animationstart', 'transitionrun']) {
    const entries = p.documentListeners.get(type) ?? [];
    expect(entries.length, type).toBeGreaterThan(0);
    expect(entries.every((e) => e.capture), `${type} registrations all capture=true`).toBe(true);
  }
});

it('nested iframe insertion: wrapper-subtree, open-shadow and closed-shadow frames sync from the insertion walk (deduped)', () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_set_paused(true);
  win.__truongpaper_set_volume(0.4);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2, brightness: 0.5 });
  const expectSynced = (frame: ReturnType<typeof p.makeIframe>, label: string) => {
    expect(frame.loadHandlerCount(), label).toBe(1);
    expect(frame.state?.paused, label).toBe(true);
    expect(frame.state?.volume, label).toBe(0.4);
    expect(frame.state?.adjustments, label).toMatchObject({ playbackSpeed: 2, brightness: 0.5 });
  };
  // Wrapper subtree: frame is a GRANDchild (wrapper > inner > frame) —
  // only the recursive insertion walk reaches it; a querySelectorAll on
  // the added node alone (or a direct-child check) would miss it.
  const wrappedFrame = p.makeIframe();
  const innerWrap = new p.FakeElement();
  innerWrap.children.push(wrappedFrame);
  const wrapper = new p.FakeElement();
  wrapper.children.push(innerWrap);
  p.mutationObservers[0].cb([{ addedNodes: [wrapper] }]);
  expectSynced(wrappedFrame, 'wrapper-subtree frame');
  // Open shadow subtree: host > shadow root > wrap > frame.
  const shadowHost = new p.FakeElement();
  const openShadow = shadowHost.attachShadow({ mode: 'open' });
  const shadowFrame = p.makeIframe();
  const shadowWrap = new p.FakeElement();
  shadowWrap.children.push(shadowFrame);
  openShadow.elements.push(shadowWrap);
  p.mutationObservers[0].cb([{ addedNodes: [shadowHost] }]);
  expectSynced(shadowFrame, 'open-shadow frame');
  // Closed shadow subtree: host.shadowRoot is null, reached only through
  // the wired closed-root registry the insertion walk consults.
  const closedHost = new p.FakeElement();
  const closedShadow = closedHost.attachShadow({ mode: 'closed' });
  expect(closedHost.shadowRoot).toBeNull();
  const closedFrame = p.makeIframe();
  closedShadow.elements.push(closedFrame);
  p.mutationObservers[0].cb([{ addedNodes: [closedHost] }]);
  expectSynced(closedFrame, 'closed-shadow frame');
  // Dedupe: re-reporting the same insertions in a later batch must not
  // re-register the load handler or re-apply (syncedSubframes guard).
  p.mutationObservers[0].cb([{ addedNodes: [wrapper] }, { addedNodes: [shadowHost] }]);
  expect(wrappedFrame.loadHandlerCount()).toBe(1);
  expect(shadowFrame.loadHandlerCount()).toBe(1);
  win.__truongpaper_set_paused(false);
});

it('init-time sync: a frame present BEFORE the preload ran is synced at install, then follows host state and navigation', () => {
  const p = page(true, { withPreExistingIframe: true });
  const { win } = p;
  const frame = p.preIframe!;
  expect(frame).toBeTruthy();
  // Install-time scan synced it with the preload's DEFAULTS (unpaused,
  // master volume 0, no adjustments yet) and retained the load handler —
  // no insertion record ever fired for this frame.
  expect(frame.loadHandlerCount()).toBe(1);
  expect(frame.state).toEqual({ paused: false, volume: 0, adjustments: undefined });
  // At install the host token is not locked yet (null — the harness
  // authenticates after the preload evaluates), so the init-time sync
  // calls with a null token; host-state propagations after that carry
  // the real token (asserted on the navigated window below).
  expect(frame.contentWindow.__truongpaper_set_paused as ReturnType<typeof vi.fn>)
    .toHaveBeenCalledWith(null, false);
  // Host changes propagate to the init-synced frame like any synced one.
  win.__truongpaper_set_paused(true);
  win.__truongpaper_set_volume(0.7);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
  expect(frame.state?.paused).toBe(true);
  expect(frame.state?.volume).toBe(0.7);
  expect(frame.state?.adjustments).toMatchObject({ playbackSpeed: 3 });
  // Navigation re-syncs via the handler retained at init.
  const freshWindow = frame.replaceContentWindow();
  frame.fireLoad();
  expect(frame.state?.paused).toBe(true);
  expect(frame.state?.volume).toBe(0.7);
  expect(frame.state?.adjustments).toMatchObject({ playbackSpeed: 3 });
  expect(freshWindow.__truongpaper_set_paused as ReturnType<typeof vi.fn>).toHaveBeenCalledWith('test-host-token', true);
  win.__truongpaper_set_paused(false);
});

it('propagatePausedToSubframes reaches document AND shadow-root iframes (selector-aware querySelectorAll)', () => {
  const p = page();
  const { win } = p;
  // Document-level frame + a shadow-tree frame (plus a non-frame element
  // in the same shadow tree that an unfiltered '*' return would wrongly
  // treat as a frame candidate).
  const docFrame = p.makeIframe();
  p.documentIframes.push(docFrame);
  const host = new p.FakeElement();
  const shadow = host.attachShadow({ mode: 'open' });
  const shadowFrame = p.makeIframe();
  shadow.elements.push(new p.FakeElement(), shadowFrame);
  const docPaused = docFrame.contentWindow.__truongpaper_set_paused as ReturnType<typeof vi.fn>;
  const shadowPaused = shadowFrame.contentWindow.__truongpaper_set_paused as ReturnType<typeof vi.fn>;
  win.__truongpaper_set_paused(true);
  expect(docPaused).toHaveBeenCalledWith('test-host-token', true);
  expect(shadowPaused).toHaveBeenCalledWith('test-host-token', true);
  win.__truongpaper_set_paused(false);
  expect(docPaused).toHaveBeenCalledWith('test-host-token', false);
  expect(shadowPaused).toHaveBeenCalledWith('test-host-token', false);
  expect(docPaused.mock.calls.length).toBe(2);
  expect(shadowPaused.mock.calls.length).toBe(2);
});

it('round-27 #13: an iframe nested in a div in a shadow root receives host pause/volume propagation (descendant query)', () => {
  const p = page();
  const { win } = p;
  const host = new p.FakeElement();
  const shadow = host.attachShadow({ mode: 'open' });
  const div = new p.FakeElement();
  const nestedFrame = p.makeIframe();
  div.children.push(nestedFrame);
  shadow.elements.push(div);
  // Fake fidelity pin: the root's iframe query is a descendant search.
  expect(shadow.querySelectorAll('iframe')).toEqual([nestedFrame]);
  const pausedFn = nestedFrame.contentWindow.__truongpaper_set_paused as ReturnType<typeof vi.fn>;
  const volumeFn = nestedFrame.contentWindow.__truongpaper_set_volume as ReturnType<typeof vi.fn>;
  win.__truongpaper_set_paused(true);
  expect(pausedFn).toHaveBeenCalledWith('test-host-token', true);
  expect(nestedFrame.state?.paused).toBe(true);
  win.__truongpaper_set_volume(0.375);
  expect(volumeFn).toHaveBeenCalledWith('test-host-token', 0.375);
  win.__truongpaper_set_paused(false);
  expect(pausedFn).toHaveBeenCalledWith('test-host-token', false);
  expect(nestedFrame.state?.paused).toBe(false);
});

it('round-36 #22: iframe propagation guards — THROWING contentWindow getter between good frames (paused/volume/adjustments + load sync) and THROWING document/shadow frame queries do not skip good frames', () => {
  // Leg A — contentWindow getter throws on the MIDDLE frame: propagation
  // per frame is guarded, so good frames on both sides still sync and
  // the host calls themselves do not throw.
  {
    const p = page();
    const { win } = p;
    const good1 = p.makeIframe();
    const bad = p.makeIframe();
    Object.defineProperty(bad, 'contentWindow', {
      configurable: true,
      get: () => { throw new Error('cross-origin contentWindow'); },
    });
    const good2 = p.makeIframe();
    p.documentIframes.push(good1, bad, good2);
    expect(() => win.__truongpaper_set_paused(true)).not.toThrow();
    expect(good1.state?.paused).toBe(true);
    expect(good2.state?.paused).toBe(true); // CONTINUED past the throwing getter
    expect(() => win.__truongpaper_set_volume(0.6)).not.toThrow();
    expect(good1.state?.volume).toBe(0.6);
    expect(good2.state?.volume).toBe(0.6);
    expect(() => win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 })).not.toThrow();
    expect(good1.state?.adjustments).toMatchObject({ playbackSpeed: 3 });
    expect(good2.state?.adjustments).toMatchObject({ playbackSpeed: 3 });
    // Insertion/load sync for a throwing-getter frame: registering the
    // load handler + immediate apply is guarded; a following good frame
    // in the same insertion batch still syncs.
    const bad2 = p.makeIframe();
    Object.defineProperty(bad2, 'contentWindow', {
      configurable: true,
      get: () => { throw new Error('cross-origin contentWindow (insert)'); },
    });
    const good3 = p.makeIframe();
    expect(() => p.mutationObservers[0].cb([{ addedNodes: [bad2, good3] }])).not.toThrow();
    expect(good3.loadHandlerCount()).toBe(1);
    expect(good3.state?.paused).toBe(true);
    expect(good3.state?.volume).toBe(0.6);
    // Round-37 #24: the throwing-getter frame's insertion sync registered
    // exactly ONE load handler (guarded registration landed before the
    // contentWindow throw) — a duplicate registration would double-apply
    // on fireLoad, a missing one would strand the frame unsynced.
    expect(bad2.loadHandlerCount()).toBe(1);
    expect(() => bad2.fireLoad()).not.toThrow();
    expect(bad2.loadHandlerCount()).toBe(1); // firing does not re-register
    win.__truongpaper_set_paused(false);
    expect(good1.state?.paused).toBe(false);
    expect(good2.state?.paused).toBe(false);
  }
  // Leg B — document.querySelectorAll('iframe') THROWS: the shadow-root
  // frame query leg still propagates (per-root guard).
  {
    const p = page();
    const { win } = p;
    const host = new p.FakeElement();
    const shadow = host.attachShadow({ mode: 'open' });
    const shadowFrame = p.makeIframe();
    shadow.elements.push(shadowFrame);
    const realDocQuery = p.document.querySelectorAll;
    p.document.querySelectorAll = (selector?: string) => {
      if (typeof selector === 'string' && selector.includes('iframe')) throw new Error('document iframe query unavailable');
      return realDocQuery(selector);
    };
    expect(() => win.__truongpaper_set_paused(true)).not.toThrow();
    expect(shadowFrame.state?.paused).toBe(true); // CONTINUED into the shadow leg
    p.document.querySelectorAll = realDocQuery;
    win.__truongpaper_set_paused(false);
    expect(shadowFrame.state?.paused).toBe(false);
  }
  // Leg C — a wired shadow root's querySelectorAll('iframe') THROWS: the
  // document frame leg still propagates.
  {
    const p = page();
    const { win } = p;
    const docFrame = p.makeIframe();
    p.documentIframes.push(docFrame);
    const host = new p.FakeElement();
    const shadow = host.attachShadow({ mode: 'open' });
    const shadowFrame = p.makeIframe();
    shadow.elements.push(shadowFrame);
    const realShadowQuery = shadow.querySelectorAll.bind(shadow);
    (shadow as unknown as Record<string, unknown>).querySelectorAll = (selector?: string) => {
      if (typeof selector === 'string' && selector.includes('iframe')) throw new Error('shadow iframe query unavailable');
      return realShadowQuery(selector);
    };
    expect(() => win.__truongpaper_set_paused(true)).not.toThrow();
    expect(docFrame.state?.paused).toBe(true); // document leg landed despite the throwing shadow query
    (shadow as unknown as Record<string, unknown>).querySelectorAll = realShadowQuery;
    win.__truongpaper_set_paused(false);
    expect(docFrame.state?.paused).toBe(false);
  }
});

it('a pruned CLOSED shadow root rewires when its host is removed and reinserted', () => {
  const p = page();
  const { win } = p;
  const host = new p.FakeElement();
  const closed = host.attachShadow({ mode: 'closed' });
  expect(host.shadowRoot).toBeNull();
  expect(closed.handlers.get('play') ?? []).toHaveLength(1); // wired via the attachShadow wrap
  const closedAnim = {
    id: 'closed-reinsert-anim',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  closed.animations.push(closedAnim);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(closedAnim.playbackRate).toBe(2); // collected while connected
  // Disconnect + prune (observer callback): listeners removed, no longer walked.
  host.isConnected = false;
  p.mutationObservers[0].cb([]);
  expect(closed.handlers.get('play') ?? []).toHaveLength(0);
  closedAnim.playbackRate = 1;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
  expect(closedAnim.playbackRate).toBe(1);
  // REINSERT the same host: the insertion scan must REWIRE its closed root
  // (exactly as the open-root reinsertion pins) so its animations are
  // collected/frozen again — a pruned-forever closed root would silently
  // stop being frozen even though the content is live again.
  host.isConnected = true;
  p.mutationObservers[0].cb([{ addedNodes: [host] }]);
  expect(closed.handlers.get('play') ?? []).toHaveLength(1);
  closedAnim.playbackRate = 1;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(closedAnim.playbackRate).toBe(2); // walked again after rewire
  win.__truongpaper_set_paused(true);
  expect(closedAnim.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  expect(closedAnim.playState).toBe('running');
});

it('collects shadow-root animations via root.getAnimations (rate sync, pause, resume)', () => {
  const p = page();
  const { win } = p;
  const host = new p.FakeElement();
  const shadow = host.attachShadow({ mode: 'open' });
  const shadowAnim = {
    id: 'shadow-anim',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  shadow.animations.push(shadowAnim);
  // Rate sync walks document animations AND wired shadow roots alike.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(shadowAnim.playbackRate).toBe(2);
  expect(p.animation.playbackRate).toBe(2);
  // Pause freezes the shadow animation (collectAnimations), resume replays it.
  win.__truongpaper_set_paused(true);
  expect(shadowAnim.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  expect(shadowAnim.playState).toBe('running');
});

it('ancestor scan recurses through shadow-root elements (nested pre-existing roots wired from the outer host)', () => {
  const p = page();
  const { win, idle } = p;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  // A pre-existing nested structure inserted at once: outer host -> outer
  // shadow root -> inner host (an ELEMENT of the outer root) -> inner root.
  // Neither root went through attachShadow, so only the observer's recursive
  // scan (through the root's own querySelectorAll elements) can wire them.
  const outerHost = new p.FakeElement();
  const outerShadow = new p.FakeShadowRoot();
  outerHost.shadowRoot = outerShadow;
  const innerHost = new p.FakeElement();
  outerShadow.elements.push(innerHost);
  const innerShadow = new p.FakeShadowRoot();
  innerHost.shadowRoot = innerShadow;
  p.mutationObservers[0].cb([{ addedNodes: [outerHost] }]);
  // Both roots got wired AND observed for later insertions inside them.
  expect(p.mutationObservers[0].observe).toHaveBeenCalledWith(outerShadow, { childList: true, subtree: true });
  expect(p.mutationObservers[0].observe).toHaveBeenCalledWith(innerShadow, { childList: true, subtree: true });
  idle.paused = false;
  idle.playbackRate = 1;
  innerShadow.dispatch('play', { target: innerHost, composedPath: () => [idle, innerShadow, innerHost, outerShadow, outerHost] });
  expect(idle.paused).toBe(true);
  expect(idle.playbackRate).toBe(2);
  win.__truongpaper_set_paused(false);
});

it('injected host token: locks to the seeded token, is deleted after preload, and a page-set token cannot unlock it', () => {
  const p = page(false, { injectedToken: 'injected-host-token' });
  const rawWin = p.win as unknown as Record<string, unknown>;
  // Consumed during preload init: the global is gone before page code could read it.
  expect(rawWin.__truongpaper_injected_host_token).toBeUndefined();
  const { raw, animation } = p;
  const setPaused = raw.__truongpaper_set_paused as (t: string, paused: boolean) => void;
  setPaused('wrong-token', true);
  expect(animation.playState).toBe('running');
  // A page script racing to lock its OWN token loses: already locked.
  (rawWin.__truongpaper_set_host_token as (t: string) => void)('page-token');
  setPaused('page-token', true);
  expect(animation.playState).toBe('running');
  // The harness-style post-hoc token does not unlock it either.
  setPaused('test-host-token', true);
  expect(animation.playState).toBe('running');
  // Only the injected token drives the controls.
  setPaused('injected-host-token', true);
  expect(animation.playState).toBe('paused');
  setPaused('injected-host-token', false);
  expect(animation.playState).toBe('running');
});

it('FrozenDate: subclass extends Date, Date() call returns a string, statics parse/UTC are inherited', () => {
  const p = page(true, { realDate: true, withEvent: true });
  const { win, clock, wall } = p;
  const WinDate = (win as unknown as { Date: (new (...args: never[]) => Date) & { now: () => number } }).Date;
  const start = wall.t;
  clock.t = 100;
  wall.t = start + 100;
  const WinDateCtor = WinDate as unknown as new (...args: never[]) => Date;
  class Sub extends WinDateCtor {}
  const sub = new Sub();
  expect(sub).toBeInstanceOf(Sub);
  expect(sub).toBeInstanceOf(Date);
  expect(sub.getTime()).toBe(start + 100); // subclass instances join the page clock
  expect((Sub as unknown as { now: () => number }).now()).toBe(start + 100);
  // Called without `new`, native Date() returns a string — FrozenDate mirrors it.
  const called = (WinDate as unknown as () => string)();
  expect(typeof called).toBe('string');
  expect(called).toBe(new WinDate().toString());
  // Statics inherit through the prototype chain the preload sets up.
  const WinDateStatics = WinDate as unknown as { parse: (s: string) => number; UTC: (...a: number[]) => number };
  expect(WinDateStatics.parse('1970-01-01T00:00:00.000Z')).toBe(0);
  expect(WinDateStatics.UTC(1970, 0, 1)).toBe(0);
  const SubStatics = Sub as unknown as { parse: (s: string) => number; UTC: (...a: number[]) => number };
  expect(SubStatics.parse('1970-01-01T00:00:00.000Z')).toBe(0);
  expect(SubStatics.UTC(1970, 0, 1)).toBe(0);
});

it('FrozenDate forwards multi-argument construction to the native Date (values and new.target subclass)', () => {
  const p = page(true, { realDate: true });
  const { win } = p;
  const WinDate = (win as unknown as { Date: (new (...args: any[]) => Date) & { now: () => number } }).Date;
  // Multi-arg (year, month, day, ...) construction delegates verbatim: the
  // instant is exactly the native constructor's for the same arguments, NOT
  // the frozen page clock (only NO-arg construction joins the page clock)
  // and not a single-argument truncation at the first value.
  const multi = new WinDate(2024, 0, 15, 10, 30, 45, 123);
  expect(multi.getTime()).toBe(new Date(2024, 0, 15, 10, 30, 45, 123).getTime());
  expect(multi.getFullYear()).toBe(2024);
  expect(multi.getMonth()).toBe(0);
  expect(multi.getDate()).toBe(15);
  expect(multi.getHours()).toBe(10);
  expect(multi.getMinutes()).toBe(30);
  expect(multi.getSeconds()).toBe(45);
  expect(multi.getMilliseconds()).toBe(123);
  // Single string-argument construction likewise delegates (parsed natively).
  const fromString = new WinDate('2020-01-02T03:04:05.000Z');
  expect(fromString.getTime()).toBe(Date.parse('2020-01-02T03:04:05.000Z'));
  // Explicit args stay native even while paused (the freeze only governs
  // no-arg construction / now()).
  win.__truongpaper_set_paused(true);
  expect(new WinDate(2024, 0, 15, 10, 30, 45, 123).getTime()).toBe(new Date(2024, 0, 15, 10, 30, 45, 123).getTime());
  win.__truongpaper_set_paused(false);
  // Subclass with multi-arg construction: prototype chain via new.target
  // AND the forwarded values both survive.
  const WinDateCtor = WinDate as unknown as new (...args: any[]) => Date;
  class SubDate extends WinDateCtor {}
  const sub = new SubDate(1999, 11, 31, 23, 59, 58);
  expect(sub).toBeInstanceOf(SubDate);
  expect(sub).toBeInstanceOf(Date);
  expect(sub.getTime()).toBe(new Date(1999, 11, 31, 23, 59, 58).getTime());
});

it('event timeStamp is cached per event: re-reads across pause and rate changes keep the first mapped value', () => {
  const p = page(true, { realDate: true, withEvent: true });
  const { win, clock, wall } = p;
  const start = wall.t;
  clock.t = 100;
  wall.t = start + 100;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  clock.t = 600;
  wall.t = start + 600;
  const ev = new p.FakeEventClass!('ping', clock.t);
  expect(ev.timeStamp).toBe(1100); // first read at rate 2 maps 600 -> 1100
  // Pause + real time passing: the SAME event object keeps its stamped value.
  win.__truongpaper_set_paused(true);
  clock.t = 1600;
  wall.t = start + 1600;
  expect(ev.timeStamp).toBe(1100);
  // A rate change while paused must not remap already-read events either.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 1 });
  clock.t = 2600;
  wall.t = start + 2600;
  expect(ev.timeStamp).toBe(1100);
  win.__truongpaper_set_paused(false);
  clock.t = 2700;
  wall.t = start + 2700;
  expect(ev.timeStamp).toBe(1100);
  // A NEW event first read now maps through the current clock (rate 1):
  // effective perf time is 2700-2400(paused stretch)=300 -> page 1100+100=1200... pinned via a fresh event's own mapping consistency with performance-based page time of a second read.
  const ev2 = new p.FakeEventClass!('pong', clock.t);
  expect(ev2.timeStamp).toBe(ev.timeStamp + 100);
});

it('redundant set_paused(true) while paused: no clock jump, and a single resume continues cleanly', async () => {
  const { win, clock, wall, date, playing, animation } = page();
  await playing.play();
  const start = wall.t;
  clock.t = 100;
  wall.t = start + 100;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  clock.t = 600;
  wall.t = start + 600;
  expect(clock.now()).toBe(1100);
  expect(date.now()).toBe(start + 1100);
  // Redundant pauses at DIFFERENT clock times: if a re-pause reset the
  // pause start, the frozen stretch would shrink and resume would jump.
  win.__truongpaper_set_paused(true); // t=600: the real pause
  clock.t = 1150;
  wall.t = start + 1150;
  win.__truongpaper_set_paused(true); // redundant at t=1150
  clock.t = 1400;
  wall.t = start + 1400;
  win.__truongpaper_set_paused(true); // redundant at t=1400
  expect(animation.playState).toBe('paused');
  expect(playing.paused).toBe(true);
  clock.t = 1600;
  wall.t = start + 1600;
  // Clocks stay frozen at the pause point despite the redundant pauses
  // (a guard-less re-pause would reset the pause start and jump on resume).
  expect(clock.now()).toBe(1100);
  expect(date.now()).toBe(start + 1100);
  win.__truongpaper_set_paused(false);
  clock.t = 1700;
  wall.t = start + 1700;
  expect(clock.now()).toBe(1300);
  expect(date.now()).toBe(start + 1300);
  expect(animation.playState).toBe('running');
  expect(playing.paused).toBe(false);
  // Redundant resume while running is likewise a no-op (no jump).
  win.__truongpaper_set_paused(false);
  clock.t = 1800;
  wall.t = start + 1800;
  expect(clock.now()).toBe(1500);
  expect(date.now()).toBe(start + 1500);
});

it('rate change + set_volume while paused: gain stays 0 while paused, resume thaws at the new rate and volume', () => {
  const p = page();
  const { win, clock } = p;
  const master = { gain: { value: 1 } };
  const context = {
    destination: {},
    state: 'running',
    createGain: () => master,
    addEventListener: vi.fn(),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  win.__truongpaper_set_volume(0.5);
  const node = new p.AudioNode(context);
  node.connect(context.destination);
  expect(master.gain.value).toBe(0.5);
  const tick = vi.fn();
  clock.t = 0;
  win.setTimeout(tick, 1000);
  expect(p.latestTimer()![1].delay).toBe(1000);
  clock.t = 200;
  win.__truongpaper_set_paused(true);
  expect(master.gain.value).toBe(0);
  // While paused: change rate and volume — gain must STAY 0 (paused master
  // is silent regardless of the stored volume) and no timer arms.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_volume(0.8);
  expect(master.gain.value).toBe(0);
  expect(p.timerHandles.size).toBe(0);
  clock.t = 5000;
  win.__truongpaper_set_paused(false);
  // Resume: the NEW volume applies, and the pending timer thaws at the NEW
  // rate — remaining 800 page-ms re-armed as exactly 400 native ms.
  expect(master.gain.value).toBe(0.8);
  const rearmed = p.latestTimer()!;
  expect(rearmed[1].delay).toBe(400);
  expect(p.timeout.mock.calls.at(-1)![1]).toBe(400);
  p.fireTimerHandle(rearmed[0]);
  expect(tick).toHaveBeenCalledTimes(1);
});

it('interval re-arm: rearmed delay encodes duePage (next due) after firing and after pause/resume', () => {
  const p = page();
  const { win, clock, clearTimeoutNative } = p;
  const tick = vi.fn();
  clock.t = 0;
  win.setInterval(tick, 1000);
  const armed = p.latestTimer()!;
  expect(armed[1].delay).toBe(1000); // duePage 1000, now 0
  // Fire at t=900: next duePage = max(1000+1000, 900+1000) = 2000, so the
  // re-armed native delay at t=900 is exactly 1100.
  clock.t = 900;
  p.fireTimerHandle(armed[0]);
  expect(tick).toHaveBeenCalledTimes(1);
  const rearmed = p.latestTimer()!;
  expect(rearmed[0]).not.toBe(armed[0]);
  expect(rearmed[1].delay).toBe(1100);
  // Pause at t=1500 cancels it; resume re-arms against the SAME duePage
  // (2000): remaining native delay exactly 500.
  clock.t = 1500;
  win.__truongpaper_set_paused(true);
  expect(clearTimeoutNative).toHaveBeenCalledWith(rearmed[0]);
  win.__truongpaper_set_paused(false);
  const thawed = p.latestTimer()!;
  expect(thawed[0]).not.toBe(rearmed[0]);
  expect(thawed[1].delay).toBe(500);
  p.fireTimerHandle(thawed[0]);
  expect(tick).toHaveBeenCalledTimes(2);
});

it('string timer handlers still run via the eval branch in fireTimer', () => {
  const p = page();
  const { win } = p;
  // The preload's fireTimer has an explicit string-handler branch
  // (`(0, eval)(entry.handler)`): a wallpaper calling setTimeout with a
  // string (legacy but legal) must see it evaluated on fire, like native.
  // The eval runs in the sandbox global scope where `window` is the facade,
  // so the string reaches the spy through window.
  const mark = vi.fn();
  (win as unknown as Record<string, unknown>).__tpStringMark = mark;
  (win.setTimeout as unknown as (handler: string, delay?: number) => number)("window.__tpStringMark('fired')", 100);
  const armed = p.latestTimer()!;
  expect(mark).not.toHaveBeenCalled();
  p.fireTimerHandle(armed[0]);
  expect(mark).toHaveBeenCalledTimes(1);
  expect(mark).toHaveBeenCalledWith('fired');
});

it('round-32: INVALID timer handlers (null/object) throw TypeError at the wrapper and create NO timer entry', async () => {
  const p = page();
  const { win } = p;
  const setTimeoutBad = win.setTimeout as unknown as (handler: unknown, delay?: number) => number;
  const setIntervalBad = win.setInterval as unknown as (handler: unknown, delay?: number) => number;
  expect(p.timerHandles.size).toBe(0);
  // Native shape: a handler that is neither callable nor a string throws
  // TypeError SYNCHRONOUSLY — for both APIs and both invalid shapes. The
  // preload runs in a vm realm, so its TypeError fails host `instanceof`;
  // pin by NAME (+ the native message) instead.
  const thrownName = (fn: () => unknown): string => {
    try { fn(); } catch (err) { return (err as Error).name; }
    return '';
  };
  expect(thrownName(() => setTimeoutBad(null, 100))).toBe('TypeError');
  expect(() => setTimeoutBad(null, 100)).toThrow(/Failed to execute 'setTimeout' on 'Window': parameter 1 is not of type 'Function'/);
  expect(thrownName(() => setTimeoutBad({}, 100))).toBe('TypeError');
  expect(thrownName(() => setIntervalBad(null, 100))).toBe('TypeError');
  expect(() => setIntervalBad({}, 100)).toThrow(/Failed to execute 'setInterval' on 'Window': parameter 1 is not of type 'Function'/);
  // NO entry was created by any rejected call: the native timer registry
  // is still empty (a wrapper that accepted then no-opped would leave a
  // dead pendingTimers entry whose interval reschedules forever).
  expect(p.timerHandles.size).toBe(0);
  expect(p.latestTimer()).toBeUndefined();
  // Positive control: a valid function handler still arms exactly one
  // native timer — so the zero-size pins above are live, not a dead fake.
  const id = win.setTimeout(() => {}, 100);
  expect(id).toBeGreaterThan(0);
  expect(p.timerHandles.size).toBe(1);
});

it('round-22: a resource reset while DETACHED (host unpaused) withdraws detached-resume and was-playing parks', async () => {
  const p = page();
  const { win, playing } = p;
  const observer = p.mutationObservers[0];
  const fireRecords = (records: unknown[]) => observer.cb(records as never);
  // Leg 1 — post-thaw detached-resume park: played, host-paused,
  // removed while paused (parked), thawed while detached (park kept,
  // ghost not played), then a src reset while detached+unpaused.
  // The reset must withdraw the park: reinsertion must NOT play the
  // new resource the page never played.
  await playing.play();
  win.__truongpaper_set_paused(true);
  expect(playing.paused).toBe(true);
  playing.isConnected = false;
  fireRecords([{ target: p.root, removedNodes: [playing], addedNodes: [] }]);
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(true); // thaw did not replay the ghost
  playing.src = 'swapped-while-detached.mp4';
  expect(playing.src).toBe('swapped-while-detached.mp4');
  playing.isConnected = true;
  fireRecords([{ target: p.root, addedNodes: [playing], removedNodes: [] }]);
  expect(playing.paused).toBe(true); // NOT played after the reset
  // Leg 2 — control: the same flow WITHOUT a reset replays on
  // reinsertion (the park path itself is live).
  await playing.play();
  expect(playing.paused).toBe(false);
  win.__truongpaper_set_paused(true);
  playing.isConnected = false;
  fireRecords([{ target: p.root, removedNodes: [playing], addedNodes: [] }]);
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(true);
  playing.isConnected = true;
  fireRecords([{ target: p.root, addedNodes: [playing], removedNodes: [] }]);
  expect(playing.paused).toBe(false); // replayed: no reset intervened
  // Leg 3 — unpaused was-playing park + load() reset while detached:
  // removed while actually playing (parked was-playing, still
  // sounding), then load() (native reset pauses it) while detached.
  // Reinsertion must not play the reset resource.
  playing.isConnected = false;
  fireRecords([{ target: p.root, removedNodes: [playing], addedNodes: [] }]);
  expect(playing.paused).toBe(false); // still sounding detached
  playing.load();
  expect(playing.paused).toBe(true); // native load reset
  playing.isConnected = true;
  fireRecords([{ target: p.root, addedNodes: [playing], removedNodes: [] }]);
  expect(playing.paused).toBe(true); // NOT replayed after the reset
});

it('round-23: detached-resume park withdrawal at the OTHER reset sites (srcObject / attribute / <source> / emptied) while detached+unpaused', async () => {
  // Twins of the src/load legs above for every remaining reset site:
  // each clears unconditionally (clearDeferredPlay also unparks), so a
  // reset while detached+unpaused (post-thaw park) must withdraw the
  // park — reinsertion must NOT play the new resource. A paused-only
  // or src-only clear at any site would resurrect it on reinsertion.
  const p = page();
  const { win, playing } = p;
  const observer = p.mutationObservers[0];
  const fireRecords = (records: unknown[]) => observer.cb(records as never);
  const parkDetachedResume = async () => {
    await playing.play();
    expect(playing.paused).toBe(false);
    win.__truongpaper_set_paused(true);
    expect(playing.paused).toBe(true);
    playing.isConnected = false;
    fireRecords([{ target: p.root, removedNodes: [playing], addedNodes: [] }]);
    win.__truongpaper_set_paused(false);
    expect(playing.paused).toBe(true); // park kept through thaw (ghost not played)
  };
  const reinsert = () => {
    playing.isConnected = true;
    fireRecords([{ target: p.root, addedNodes: [playing], removedNodes: [] }]);
  };
  // Leg A — srcObject assignment while detached+unpaused.
  await parkDetachedResume();
  const stream = { fakeStream: true };
  playing.srcObject = stream;
  expect(playing.srcObject).toBe(stream);
  reinsert();
  expect(playing.paused).toBe(true); // NOT played: park withdrawn by srcObject reset
  // Leg B — setAttribute('src') while detached+unpaused.
  await parkDetachedResume();
  playing.setAttribute('src', 'attr-detached.mp4');
  expect(playing.src).toBe('attr-detached.mp4');
  reinsert();
  expect(playing.paused).toBe(true); // NOT played
  // Leg C — <source> child src swap while detached+unpaused.
  await parkDetachedResume();
  const source = new p.FakeSourceElement();
  source.parentNode = playing;
  source.src = 'source-detached.mp4';
  expect(source.src).toBe('source-detached.mp4');
  reinsert();
  expect(playing.paused).toBe(true); // NOT played
  // Leg D — emptied event while detached+unpaused.
  await parkDetachedResume();
  playing.dispatchEvent(new Event('emptied'));
  reinsert();
  expect(playing.paused).toBe(true); // NOT played
});

it('round-22: pause/volume/rate sweeps reach detached was-playing parks (park kept for resume)', async () => {
  const p = page();
  const { win } = p;
  const observer = p.mutationObservers[0];
  const fireRecords = (records: unknown[]) => observer.cb(records as never);
  // A stray element outside the document query's fixture list, so
  // only the activeMedia/detached-park sweeps can reach it.
  const stray = new p.Media();
  await stray.play();
  expect(stray.paused).toBe(false);
  stray.isConnected = false;
  fireRecords([{ target: p.root, removedNodes: [stray], addedNodes: [] }]);
  expect(stray.paused).toBe(false); // sounding while detached (parked)
  // Volume while detached.
  win.__truongpaper_set_volume(0.375);
  expect(stray.outputLevel()).toBeCloseTo(0.375);
  // Rate while detached.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(stray.playbackRate).toBe(2);
  // Host pause while detached: silenced despite leaving activeMedia.
  win.__truongpaper_set_paused(true);
  expect(stray.paused).toBe(true);
  // Thaw while still detached: no ghost replay...
  win.__truongpaper_set_paused(false);
  expect(stray.paused).toBe(true);
  // ...but the park kept the intent: reinsertion resumes it, at the
  // rate set while detached.
  stray.isConnected = true;
  fireRecords([{ target: p.root, addedNodes: [stray], removedNodes: [] }]);
  expect(stray.paused).toBe(false);
  expect(stray.playbackRate).toBe(2);
});

it('round-22: reattachDetachedMedia syncs playbackRate (host rate changed while detached-resume-parked)', async () => {
  const p = page();
  const { win } = p;
  const observer = p.mutationObservers[0];
  const fireRecords = (records: unknown[]) => observer.cb(records as never);
  const m = new p.Media();
  await m.play();
  win.__truongpaper_set_paused(true);
  expect(m.paused).toBe(true);
  m.isConnected = false;
  fireRecords([{ target: p.root, removedNodes: [m], addedNodes: [] }]);
  // Rate + volume change while detached-resume-parked (not in the
  // detached-playing sweeps): both stay stale until reinsertion.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_volume(0.5);
  expect(m.playbackRate).toBe(1);
  win.__truongpaper_set_paused(false);
  expect(m.paused).toBe(true); // thaw did not replay the detached ghost
  m.isConnected = true;
  fireRecords([{ target: p.root, addedNodes: [m], removedNodes: [] }]);
  expect(m.paused).toBe(false); // resumed on reinsertion
  expect(m.playbackRate).toBe(2); // rate synced on reattach
  expect(m.outputLevel()).toBeCloseTo(0.5); // volume synced (trackMedia)
});

it('round-22: setAttributeNS/removeAttributeNS src resets (media and <source>) discard the deferred play; unrelated NS attrs do not', async () => {
  const p = page();
  const { win, idle, playing } = p;
  // Leg 1 — media setAttributeNS('src').
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  idle.setAttributeNS(null, 'src', 'ns-replacement.mp4');
  expect(idle.src).toBe('ns-replacement.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg 2 — media removeAttributeNS('src').
  win.__truongpaper_set_paused(true);
  await idle.play();
  idle.removeAttributeNS(null, 'src');
  expect(idle.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  // Leg 3 — <source> setAttributeNS('src') resets its parent media.
  const source = new p.FakeSourceElement();
  source.parentNode = idle;
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  source.setAttributeNS(null, 'src', 'source-ns.mp4');
  expect(source.src).toBe('source-ns.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg 4 — <source> removeAttributeNS('src').
  win.__truongpaper_set_paused(true);
  await idle.play();
  source.removeAttributeNS(null, 'src');
  expect(source.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  // Leg 5 — an unrelated NS attribute is NOT a resource reset.
  win.__truongpaper_set_paused(true);
  await idle.play();
  idle.setAttributeNS(null, 'poster', 'poster.png');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // replayed
  // Leg 6 — NodeNS forms: setAttributeNodeNS(src node) discards.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  idle.setAttributeNodeNS(null, { name: 'src', value: 'node-ns.mp4' });
  expect(idle.src).toBe('node-ns.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg 7 (round-23 #98) — media removeAttributeNodeNS(localName)
  // discards: attach a real FakeAttr first (owner reflects on attach),
  // arm the deferred play AFTER the attach, then remove by local name.
  const removableNode = new p.FakeAttr('src', 'node-remove-ns.mp4');
  idle.setAttributeNode(removableNode);
  expect(removableNode.ownerElement).toBe(idle);
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  idle.removeAttributeNodeNS(null, 'src');
  expect(removableNode.ownerElement).toBeNull(); // detach tracked by the fake
  expect(idle.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg 8 (round-23 #98) — <source> NodeNS forms reset the parent media:
  // setAttributeNodeNS(src node) discards, and a later
  // removeAttributeNodeNS('src') discards a re-armed deferred play.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  source.setAttributeNodeNS(null, { name: 'src', value: 'source-node-ns.mp4' });
  expect(source.src).toBe('source-node-ns.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  win.__truongpaper_set_paused(true);
  await idle.play();
  source.removeAttributeNodeNS(null, 'src');
  expect(source.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  // Leg 9 (round-23 #98) — PREFIXED foreign-ns src: the preload resets
  // on the LOCAL name ('xlink:src' → 'src') regardless of namespace,
  // while the fake (namespace fidelity) must NOT reflect the foreign
  // attribute into idle.src.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  idle.setAttributeNS('http://www.w3.org/1999/xlink', 'xlink:src', 'prefixed.mp4');
  expect(idle.src).toBe(''); // foreign ns: no reflection into the IDL
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed: local-name reset still discards
  expect(playing.paused).toBe(false); // control replayed
  // Leg 10 (round-23 #98) — NS srcObject forms discard like NS src:
  // setAttributeNS('srcObject') and removeAttributeNS('srcObject')
  // (case-folded local name) both reset; neither reflects (srcObject
  // is IDL-only, no content-attribute reflection in the fake).
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  idle.setAttributeNS(null, 'srcObject', 'ns-stream');
  expect(idle.srcObject).toBeNull();
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  win.__truongpaper_set_paused(true);
  await idle.play();
  idle.removeAttributeNS(null, 'srcObject');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  // Leg 11 (round-23 #98) — foreign-ns NODE attachment is tracked by
  // the fake without reflecting: ownerElement attaches/detaches, src
  // untouched; a namespace-mismatched nodeNS attach throws.
  const foreignNode = { name: 'src', value: 'foreign.mp4', namespace: 'http://example.com/ns' };
  idle.setAttributeNodeNS('http://example.com/ns', foreignNode);
  expect((foreignNode as { ownerElement?: unknown }).ownerElement).toBe(idle);
  expect(idle.src).toBe(''); // foreign ns node does not reflect
  idle.removeAttributeNodeNS('http://example.com/ns', 'src');
  expect((foreignNode as { ownerElement?: unknown }).ownerElement).toBeNull();
  expect(() => idle.setAttributeNodeNS('http://example.com/ns', { name: 'src', value: 'mismatch.mp4', namespace: 'http://other.example/ns' }))
    .toThrow(/namespace mismatch/);
});

it('round-24: string-set updates the attached Attr node IN PLACE (media, identity retained; removeAttributeNode(old) afterwards MUST succeed)', async () => {
  const p = page();
  const { idle } = p;
  // Media twin of the <source> pin in the attachment-semantics test:
  // attach a real FakeAttr, string-set over it, and the SAME node must
  // stay associated with the new value (real DOM set-attribute-value),
  // then removeAttributeNode(that node) succeeds and clears src.
  const node = new p.FakeAttr('src', 'one.mp4');
  idle.setAttributeNode(node);
  expect(node.ownerElement).toBe(idle);
  idle.setAttribute('src', 'two.mp4');
  expect(node.ownerElement).toBe(idle); // identity retained, not detached
  expect(node.value).toBe('two.mp4'); // updated in place
  expect(idle.src).toBe('two.mp4');
  expect(idle.getAttribute('src')).toBe('two.mp4');
  // setAttributeNS (null ns) takes the same in-place path.
  idle.setAttributeNS(null, 'src', 'three.mp4');
  expect(node.ownerElement).toBe(idle);
  expect(node.value).toBe('three.mp4');
  expect(idle.src).toBe('three.mp4');
  expect(idle.removeAttributeNode(node)).toBe(node); // MUST succeed per browser
  expect(node.ownerElement).toBeNull();
  expect(idle.src).toBe('');
  expect(idle.getAttribute('src')).toBeNull();
});

it('round-24: FakeAttr value-write REFLECTION via real attach (owner src + getAttribute track the node value; <source> twin)', async () => {
  const p = page();
  const { idle } = p;
  // Media: attach through setAttributeNode, then write the node's value:
  // the owner's reflected src and attribute map must follow (live Attr),
  // without the write routing through the IDL src setter.
  const mediaAttr = new p.FakeAttr('src', 'attached-one.mp4');
  idle.setAttributeNode(mediaAttr);
  expect(idle.src).toBe('attached-one.mp4');
  expect(idle.getAttribute('src')).toBe('attached-one.mp4');
  mediaAttr.value = 'attached-two.mp4';
  expect(idle.src).toBe('attached-two.mp4');
  expect(idle.getAttribute('src')).toBe('attached-two.mp4');
  // <source> twin: parentNode set, attach, value write reflects into the
  // source's src/getAttribute.
  const source = new p.FakeSourceElement();
  source.parentNode = idle;
  const sourceAttr = new p.FakeAttr('src', 'source-one.mp4');
  source.setAttributeNode(sourceAttr);
  expect(source.src).toBe('source-one.mp4');
  sourceAttr.value = 'source-two.mp4';
  expect(source.src).toBe('source-two.mp4');
  expect(source.getAttribute('src')).toBe('source-two.mp4');
});

it('round-35: setAttributeNS CREATES attached FakeAttr nodes (null + foreign, media + <source>); foreign removeAttributeNS detaches; NS-seeded present/absent removeAttributeNodeNS legs', async () => {
  const p = page();
  const { idle } = p;
  const source = new p.FakeSourceElement();
  source.parentNode = idle;
  idle.children.push(source);
  const FOREIGN = 'urn:foreign35';
  // Leg 1 — seeded nodes are FakeAttr INSTANCES (string + toggle seeding):
  // the node probe returns the attached node carrying namespace null.
  idle.setAttribute('poster', 'seeded-poster.png');
  const posterNode = idle.getAttributeNodeNS(null, 'poster') as InstanceType<typeof p.FakeAttr> | null;
  expect(posterNode).toBeInstanceOf(p.FakeAttr);
  expect(posterNode!.namespace).toBeNull();
  expect(posterNode!.ownerElement).toBe(idle);
  expect(posterNode!.value).toBe('seeded-poster.png');
  idle.toggleAttribute('data-seeded-toggle');
  const toggleNode = idle.getAttributeNodeNS(null, 'data-seeded-toggle');
  expect(toggleNode).toBeInstanceOf(p.FakeAttr);
  // Leg 2 — NULL-ns setAttributeNS first set creates the attached node and
  // reflects like setAttribute.
  idle.setAttributeNS(null, 'src', 'ns-null-seed.mp4');
  const nullNode = idle.getAttributeNodeNS(null, 'src') as InstanceType<typeof p.FakeAttr> | null;
  expect(nullNode).toBeInstanceOf(p.FakeAttr);
  expect(nullNode!.namespace).toBeNull();
  expect(nullNode!.ownerElement).toBe(idle);
  expect(nullNode!.value).toBe('ns-null-seed.mp4');
  expect(idle.src).toBe('ns-null-seed.mp4');
  // Leg 3 — FOREIGN setAttributeNS first set creates an attached node
  // CARRYING the namespace, without reflecting into src/getAttribute.
  idle.setAttributeNS(FOREIGN, 'src', 'foreign-seed.mp4');
  const foreignNode = idle.getAttributeNodeNS(FOREIGN, 'src') as InstanceType<typeof p.FakeAttr> | null;
  expect(foreignNode).toBeInstanceOf(p.FakeAttr);
  expect(foreignNode!.namespace).toBe(FOREIGN);
  expect(foreignNode!.ownerElement).toBe(idle);
  expect(foreignNode!.value).toBe('foreign-seed.mp4');
  expect(idle.getAttributeNS(FOREIGN, 'src')).toBe('foreign-seed.mp4');
  expect(idle.src).toBe('ns-null-seed.mp4'); // unchanged: foreign never reflects
  expect(idle.getAttribute('src')).toBe('ns-null-seed.mp4');
  // Leg 4 — <source> twins: null-ns seed reflects, foreign seed attaches
  // namespace-carrying without reflecting.
  source.setAttributeNS(null, 'src', 'source-ns-seed.mp4');
  const sourceNullNode = source.getAttributeNodeNS(null, 'src') as InstanceType<typeof p.FakeAttr> | null;
  expect(sourceNullNode).toBeInstanceOf(p.FakeAttr);
  expect(sourceNullNode!.ownerElement).toBe(source);
  expect(source.src).toBe('source-ns-seed.mp4');
  source.setAttributeNS(FOREIGN, 'src', 'source-foreign-seed.mp4');
  const sourceForeignNode = source.getAttributeNodeNS(FOREIGN, 'src') as InstanceType<typeof p.FakeAttr> | null;
  expect(sourceForeignNode).toBeInstanceOf(p.FakeAttr);
  expect(sourceForeignNode!.namespace).toBe(FOREIGN);
  expect(sourceForeignNode!.ownerElement).toBe(source);
  expect(source.src).toBe('source-ns-seed.mp4'); // unchanged
  // Leg 5 — foreign removeAttributeNS DETACHES the seeded node (value and
  // node probe agree afterwards); the null-ns node is untouched.
  idle.removeAttributeNS(FOREIGN, 'src');
  expect(foreignNode!.ownerElement).toBeNull();
  expect(idle.getAttributeNodeNS(FOREIGN, 'src')).toBeNull();
  expect(idle.hasAttributeNS(FOREIGN, 'src')).toBe(false);
  expect(idle.getAttributeNodeNS(null, 'src')).toBe(nullNode);
  // Leg 6 — NS-seeded PRESENT removeAttributeNodeNS returns the seeded
  // node by identity and detaches it (media), then ABSENT throws.
  idle.setAttributeNS(FOREIGN, 'src', 'foreign-reseed.mp4');
  const reseeded = idle.getAttributeNodeNS(FOREIGN, 'src');
  expect(reseeded).toBeInstanceOf(p.FakeAttr);
  expect(idle.removeAttributeNodeNS(FOREIGN, 'src')).toBe(reseeded);
  expect((reseeded as InstanceType<typeof p.FakeAttr>).ownerElement).toBeNull();
  expect(() => idle.removeAttributeNodeNS(FOREIGN, 'src')).toThrow(/not associated/);
  expect(() => idle.removeAttributeNodeNS(null, 'never-seeded-attr')).toThrow(/not associated/);
  // Leg 7 — <source> present/absent twins.
  expect(source.removeAttributeNodeNS(FOREIGN, 'src')).toBe(sourceForeignNode);
  expect(sourceForeignNode!.ownerElement).toBeNull();
  expect(() => source.removeAttributeNodeNS(FOREIGN, 'src')).toThrow(/not associated/);
});

it('round-35: foreign setAttributeNodeNS / setNamedItemNS in-use Attr THROWS like the non-NS forms; foreign Attr value-write trap discards deferred without reflecting', async () => {
  const p = page();
  const { win, idle, playing } = p;
  const source = new p.FakeSourceElement();
  source.parentNode = idle;
  const otherSource = new p.FakeSourceElement();
  otherSource.parentNode = playing;
  const FOREIGN = 'urn:inuse35';
  // Leg 1 — foreign setAttributeNodeNS in-use: an Attr already owned by
  // idle cannot be attached to playing (throws, stays idle's).
  const node = new p.FakeAttr('src', 'inuse-foreign.mp4', FOREIGN);
  idle.setAttributeNodeNS(FOREIGN, node);
  expect(node.ownerElement).toBe(idle);
  expect(idle.src).toBe(''); // foreign attach does not reflect
  expect(() => playing.setAttributeNodeNS(FOREIGN, node)).toThrow(/already in use/);
  expect(node.ownerElement).toBe(idle);
  expect(idle.getAttributeNodeNS(FOREIGN, 'src')).toBe(node);
  expect(playing.getAttributeNodeNS(FOREIGN, 'src')).toBeNull();
  // Leg 2 — foreign setNamedItemNS in-use twin (the attributes map path).
  // A distinct local name ('poster') so this attach does not REPLACE the
  // leg-1 (ns,'src') node the value-write trap leg below writes through.
  const mapNode = new p.FakeAttr('poster', 'inuse-map-foreign.png', FOREIGN);
  idle.attributes.setNamedItemNS(FOREIGN, mapNode);
  expect(mapNode.ownerElement).toBe(idle);
  expect(() => playing.attributes.setNamedItemNS(FOREIGN, mapNode)).toThrow(/already in use/);
  expect(mapNode.ownerElement).toBe(idle);
  // Leg 3 — <source> foreign in-use twin.
  const sourceNode = new p.FakeAttr('src', 'source-inuse-foreign.mp4', FOREIGN);
  source.setAttributeNodeNS(FOREIGN, sourceNode);
  expect(sourceNode.ownerElement).toBe(source);
  expect(() => otherSource.setAttributeNodeNS(FOREIGN, sourceNode)).toThrow(/already in use/);
  expect(sourceNode.ownerElement).toBe(source);
  // Leg 4 — foreign Attr VALUE-WRITE trap (media): writing the attached
  // foreign node's value discards the owner's deferred play (the trap is
  // local-name based, namespace-blind — cf. the prefixed-xlink leg) while
  // the fake's storage keeps the write foreign: (ns,local) updated, the
  // reflected src / no-namespace attribute untouched.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  node.value = 'foreign-changed.mp4';
  expect(idle.getAttributeNS(FOREIGN, 'src')).toBe('foreign-changed.mp4');
  expect(idle.src).toBe('');
  expect(idle.getAttribute('src')).toBeNull();
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed: trap discarded the deferred play
  expect(playing.paused).toBe(false); // control replayed
  // Leg 5 — <source> foreign value-write trap twin: the PARENT media's
  // deferred play is discarded, source.src stays unreflected.
  win.__truongpaper_set_paused(true);
  await idle.play();
  sourceNode.value = 'source-foreign-changed.mp4';
  expect(source.getAttributeNS(FOREIGN, 'src')).toBe('source-foreign-changed.mp4');
  expect(source.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
});

it('round-24: NS legs completion — <source> prefixed xlink:src (set+remove), media NodeNS srcObject (set+remove), <source> NodeNS mismatch throws after the pre-native parent clear', async () => {
  const p = page();
  const { win, idle, playing } = p;
  const source = new p.FakeSourceElement();
  source.parentNode = idle;
  // Leg A — <source> PREFIXED foreign-ns setAttributeNS('xlink:src'):
  // the setter takes a QUALIFIED name (real DOM parses prefix+local, so
  // it stores local 'src' in the xlink namespace); the preload wrap
  // resets on that local name and discards the PARENT's deferred play;
  // the foreign value must not reflect into source.src.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  source.setAttributeNS('http://www.w3.org/1999/xlink', 'xlink:src', 'source-prefixed.mp4');
  expect(source.src).toBe('');
  // Round-36 #20 getter semantics: has/getAttributeNS take the local
  // name VERBATIM — 'href'/'src' hit, the prefixed 'xlink:src' MISSES
  // the stored local 'src' (a prefix-stripping getter would falsely hit).
  expect(source.hasAttributeNS('http://www.w3.org/1999/xlink', 'src')).toBe(true);
  expect(source.getAttributeNS('http://www.w3.org/1999/xlink', 'src')).toBe('source-prefixed.mp4');
  expect(source.hasAttributeNS('http://www.w3.org/1999/xlink', 'xlink:src')).toBe(false);
  expect(source.getAttributeNS('http://www.w3.org/1999/xlink', 'xlink:src')).toBeNull();
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false);
  // Leg B — <source> removeAttributeNS in REAL-DOM form: the remover
  // takes the LOCAL name verbatim ('src', not 'xlink:src'), so the
  // presence probe (hasAttributeNS(ns,'src')) hits the Leg-A-seeded
  // attribute and the discard fires; the attribute itself is removed.
  win.__truongpaper_set_paused(true);
  await idle.play();
  source.removeAttributeNS('http://www.w3.org/1999/xlink', 'src');
  expect(source.hasAttributeNS('http://www.w3.org/1999/xlink', 'src')).toBe(false); // attribute discarded
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed: discard pinned on the verbatim-local removal
  // Leg B2 — href getter form (the canonical xlink pair): seed via the
  // qualified setter 'xlink:href', read verbatim-'href' hits and
  // prefixed misses, remove via verbatim 'href' discards the attribute.
  source.setAttributeNS('http://www.w3.org/1999/xlink', 'xlink:href', 'source-href.mp4');
  expect(source.hasAttributeNS('http://www.w3.org/1999/xlink', 'href')).toBe(true);
  expect(source.getAttributeNS('http://www.w3.org/1999/xlink', 'href')).toBe('source-href.mp4');
  expect(source.hasAttributeNS('http://www.w3.org/1999/xlink', 'xlink:href')).toBe(false);
  expect(source.getAttributeNS('http://www.w3.org/1999/xlink', 'xlink:href')).toBeNull();
  source.removeAttributeNS('http://www.w3.org/1999/xlink', 'href');
  expect(source.hasAttributeNS('http://www.w3.org/1999/xlink', 'href')).toBe(false);
  expect(source.getAttributeNS('http://www.w3.org/1999/xlink', 'href')).toBeNull();
  expect(source.src).toBe(''); // foreign-ns href never reflected into src
  // Leg C — media NodeNS srcObject forms: setAttributeNodeNS(srcObject
  // node) and removeAttributeNodeNS('srcObject') both discard (the
  // srcObject deferred-clear twin of the string NS leg 10).
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  idle.setAttributeNodeNS(null, { name: 'srcObject', value: 'node-stream' });
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false);
  win.__truongpaper_set_paused(true);
  await idle.play();
  idle.removeAttributeNodeNS(null, 'srcObject');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  // Leg D — <source> setAttributeNodeNS namespace MISMATCH throws, but
  // the production wrap clears the parent's deferred play BEFORE the
  // native call (clear-then-call), so the parent's intent is gone even
  // though the attach threw; the control still replays.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  expect(() => source.setAttributeNodeNS('http://example.com/ns', { name: 'src', value: 'x.mp4', namespace: 'http://other.example/ns' }))
    .toThrow(/namespace mismatch/);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed: cleared pre-native
  expect(playing.paused).toBe(false);
});

it('round-36 #23: getAttributeNodeNS THROWS (fake mode) → catch falls back to hasAttributeNS probe — present discards, absent preserves (media + <source> twins)', async () => {
  const p = page();
  const { win, idle, playing } = p;
  const source = new p.FakeSourceElement();
  source.parentNode = idle;
  const throwNodeProbe = (el: unknown) => {
    (el as Record<string, unknown>).getAttributeNodeNS = () => { throw new Error('getAttributeNodeNS unavailable'); };
  };
  // Media PRESENT: seed (null,'src') first, then break the node probe.
  // The wrap's attributeNodeRemovalChanges catches the throw and falls
  // back to hasAttributeNS → present → discard before the native removal.
  idle.setAttributeNS(null, 'src', 'node-throw-present.mp4');
  throwNodeProbe(idle);
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  expect(() => idle.removeAttributeNodeNS(null, 'src')).not.toThrow();
  expect(idle.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed: fallback probe read present → discarded
  expect(playing.paused).toBe(false); // control replayed
  // Media ABSENT: fallback probe reads absent → NO discard (and the
  // native removal throws) → the deferred play survives to the thaw.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  expect(() => idle.removeAttributeNodeNS(null, 'src')).toThrow(/not associated/);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // replayed: absent removal changed nothing, intent intact
  expect(playing.paused).toBe(false);
  // <source> PRESENT twin: parent idle's deferred play discarded via the
  // same fallback on the source element.
  source.setAttributeNS(null, 'src', 'source-node-throw-present.mp4');
  throwNodeProbe(source);
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  expect(() => source.removeAttributeNodeNS(null, 'src')).not.toThrow();
  expect(source.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false);
  // <source> ABSENT twin.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  expect(() => source.removeAttributeNodeNS(null, 'src')).toThrow(/not associated/);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // replayed: no discard on absent removal
  expect(playing.paused).toBe(false);
});

it('round-24: detached-withdrawal at NS/attr reset sites while detached+unpaused (setAttributeNS src, removeAttribute src, <source> setAttributeNS)', async () => {
  // Twins of the round-23 detached legs above for the NS string forms
  // and removeAttribute: the clears are unconditional, so each site
  // must withdraw a detached-resume park — reinsertion must NOT play.
  const p = page();
  const { win, playing } = p;
  const observer = p.mutationObservers[0];
  const fireRecords = (records: unknown[]) => observer.cb(records as never);
  const parkDetachedResume = async () => {
    await playing.play();
    expect(playing.paused).toBe(false);
    win.__truongpaper_set_paused(true);
    expect(playing.paused).toBe(true);
    playing.isConnected = false;
    fireRecords([{ target: p.root, removedNodes: [playing], addedNodes: [] }]);
    win.__truongpaper_set_paused(false);
    expect(playing.paused).toBe(true); // park kept through thaw
  };
  const reinsert = () => {
    playing.isConnected = true;
    fireRecords([{ target: p.root, addedNodes: [playing], removedNodes: [] }]);
  };
  // Leg A — setAttributeNS(null,'src') while detached+unpaused.
  await parkDetachedResume();
  playing.setAttributeNS(null, 'src', 'ns-detached.mp4');
  expect(playing.src).toBe('ns-detached.mp4');
  reinsert();
  expect(playing.paused).toBe(true); // NOT played
  // Leg B — removeAttribute('src') while detached+unpaused, ISOLATED
  // (round-28 #4, reseeded round-30): a FRESH element WITH a src attribute
  // seeded BEFORE parking (so no seeding reset can mask the withdrawal),
  // parked by pause+removal, then removeAttribute('src') is the ONLY
  // resource reset after the park. (An absent-attribute removeAttribute
  // is a spec no-op and must NOT withdraw — round-30 item 3.) The
  // control repack below proves the park was live.
  const fresh = new p.Media();
  fresh.setAttribute('src', 'detached.mp4');
  const parkFresh = async () => {
    win.__truongpaper_set_paused(true);
    await fresh.play();
    expect(fresh.paused).toBe(true); // suppressed play recorded the intent
    fresh.isConnected = false;
    fireRecords([{ target: p.root, removedNodes: [fresh], addedNodes: [] }]);
    win.__truongpaper_set_paused(false);
    expect(fresh.paused).toBe(true); // park kept through thaw
  };
  const reinsertFresh = () => {
    fresh.isConnected = true;
    fireRecords([{ target: p.root, addedNodes: [fresh], removedNodes: [] }]);
  };
  await parkFresh();
  expect(fresh.getAttribute('src')).toBe('detached.mp4'); // precondition: seeded pre-park
  fresh.removeAttribute('src'); // the ONLY reset after the park
  expect(fresh.src).toBe('');
  reinsertFresh();
  expect(fresh.paused).toBe(true); // NOT played: removeAttribute withdrew the park
  // Control: the same park WITHOUT removeAttribute replays on reinsert.
  await parkFresh();
  reinsertFresh();
  expect(fresh.paused).toBe(false); // played: the park was live
  // Leg C — <source> setAttributeNS while its parent is detached+unpaused.
  await parkDetachedResume();
  const source = new p.FakeSourceElement();
  source.parentNode = playing;
  source.setAttributeNS(null, 'src', 'source-ns-detached.mp4');
  expect(source.src).toBe('source-ns-detached.mp4');
  reinsert();
  expect(playing.paused).toBe(true); // NOT played
});

it('round-31 #20/#22: ABSENT-attribute removes and force-MATCHED toggles are spec no-ops (deferred play SURVIVES); seeded-present controls discard; NS arg order pinned', async () => {
  const p = page();
  const { win } = p;
  const FOREIGN_NS = 'http://example.com/ns';
  // Helper: a fresh media element with a deferred (suppressed) play
  // recorded while host-paused, then `op`, then thaw. `seeded` legs
  // install the attribute BEFORE the pause/play so no seeding reset can
  // mask the leg under test.
  const runLeg = async (el: InstanceType<typeof p.Media>, op: () => void): Promise<boolean> => {
    win.__truongpaper_set_paused(true);
    await el.play();
    expect(el.paused).toBe(true); // suppressed: deferred intent recorded
    op();
    win.__truongpaper_set_paused(false);
    return el.paused === false; // true = deferred play survived the op
  };
  // Leg 1 — removeAttribute('src') ABSENT survives.
  const absentRemove = new p.Media();
  expect(absentRemove.hasAttribute('src')).toBe(false);
  expect(await runLeg(absentRemove, () => absentRemove.removeAttribute('src'))).toBe(true);
  // Leg 2 — removeAttribute('src') SEEDED-PRESENT discards (control).
  const presentRemove = new p.Media();
  presentRemove.setAttribute('src', 'present.mp4');
  expect(presentRemove.hasAttribute('src')).toBe(true);
  expect(await runLeg(presentRemove, () => presentRemove.removeAttribute('src'))).toBe(false);
  expect(presentRemove.hasAttribute('src')).toBe(false);
  // Leg 3 — removeAttributeNS(null,'src') ABSENT survives.
  const absentRemoveNS = new p.Media();
  expect(absentRemoveNS.hasAttributeNS(null, 'src')).toBe(false);
  expect(await runLeg(absentRemoveNS, () => absentRemoveNS.removeAttributeNS(null, 'src'))).toBe(true);
  // Leg 4 — removeAttributeNS(foreign,'src') ABSENT in that namespace
  // survives — even though the NO-NAMESPACE src is present (presence is
  // judged per (namespace, local name), and NS arg order matters).
  const foreignAbsent = new p.Media();
  foreignAbsent.setAttribute('src', 'no-ns-src.mp4');
  expect(foreignAbsent.hasAttributeNS(FOREIGN_NS, 'src')).toBe(false);
  expect(foreignAbsent.getAttributeNS(FOREIGN_NS, 'src')).toBeNull();
  expect(await runLeg(foreignAbsent, () => foreignAbsent.removeAttributeNS(FOREIGN_NS, 'src'))).toBe(true);
  expect(foreignAbsent.getAttribute('src')).toBe('no-ns-src.mp4'); // untouched
  // Leg 5 — foreign-ns PRESENT discards; the swapped-args probes miss
  // (hasAttributeNS('src', FOREIGN_NS) reads namespace 'src' / local
  // 'ns' — absent), pinning the fake's (namespace, name) arg order.
  const foreignPresent = new p.Media();
  foreignPresent.setAttributeNS(FOREIGN_NS, 'src', 'foreign.mp4');
  expect(foreignPresent.hasAttributeNS(FOREIGN_NS, 'src')).toBe(true);
  expect(foreignPresent.hasAttributeNS('src', FOREIGN_NS)).toBe(false);
  expect(foreignPresent.getAttributeNS(FOREIGN_NS, 'src')).toBe('foreign.mp4');
  expect(foreignPresent.getAttributeNS('src', FOREIGN_NS)).toBeNull();
  expect(foreignPresent.src).toBe(''); // foreign ns never reflects into src
  expect(await runLeg(foreignPresent, () => foreignPresent.removeAttributeNS(FOREIGN_NS, 'src'))).toBe(false);
  expect(foreignPresent.hasAttributeNS(FOREIGN_NS, 'src')).toBe(false);
  // Leg 6 — toggleAttribute('src', false) ABSENT (force matches absence:
  // returns false, changes nothing) survives.
  const absentToggle = new p.Media();
  expect(await runLeg(absentToggle, () => {
    expect(absentToggle.toggleAttribute('src', false)).toBe(false);
  })).toBe(true);
  expect(absentToggle.hasAttribute('src')).toBe(false);
  // Leg 7 — toggleAttribute('src', true) PRESENT (force matches presence:
  // returns true, changes nothing) survives.
  const presentToggle = new p.Media();
  presentToggle.setAttribute('src', 'kept.mp4');
  expect(await runLeg(presentToggle, () => {
    expect(presentToggle.toggleAttribute('src', true)).toBe(true);
  })).toBe(true);
  expect(presentToggle.getAttribute('src')).toBe('kept.mp4');
  // Leg 8 — toggleAttribute('src', false) PRESENT discards (force MISMATCH
  // control: the toggle really removes, a resource reset).
  const mismatchToggle = new p.Media();
  mismatchToggle.setAttribute('src', 'gone.mp4');
  expect(await runLeg(mismatchToggle, () => {
    expect(mismatchToggle.toggleAttribute('src', false)).toBe(false);
  })).toBe(false);
  expect(mismatchToggle.hasAttribute('src')).toBe(false);
  // Leg 9 — <source> removeAttribute('src') ABSENT: the PARENT's deferred
  // play survives.
  const parentAbsent = new p.Media();
  const absentSource = new p.FakeSourceElement();
  absentSource.parentNode = parentAbsent;
  expect(absentSource.hasAttribute('src')).toBe(false);
  expect(await runLeg(parentAbsent, () => absentSource.removeAttribute('src'))).toBe(true);
  // Leg 10 — <source> removeAttribute('src') SEEDED-PRESENT discards the
  // parent's deferred play (control).
  const parentPresent = new p.Media();
  const presentSource = new p.FakeSourceElement();
  presentSource.parentNode = parentPresent;
  presentSource.setAttribute('src', 'child.mp4');
  expect(await runLeg(parentPresent, () => presentSource.removeAttribute('src'))).toBe(false);
  // Leg 11 — <source> toggleAttribute('src', true) PRESENT (force-match)
  // survives; toggleAttribute('src', false) PRESENT then discards.
  const parentToggle = new p.Media();
  const toggleSource = new p.FakeSourceElement();
  toggleSource.parentNode = parentToggle;
  toggleSource.setAttribute('src', 'child-toggle.mp4');
  win.__truongpaper_set_paused(true);
  await parentToggle.play();
  expect(parentToggle.paused).toBe(true);
  expect(toggleSource.toggleAttribute('src', true)).toBe(true); // force-match: no-op
  win.__truongpaper_set_paused(false);
  expect(parentToggle.paused).toBe(false); // survived
  win.__truongpaper_set_paused(true);
  await parentToggle.play();
  expect(toggleSource.hasAttribute('src')).toBe(true);
  expect(toggleSource.toggleAttribute('src', false)).toBe(false); // force-mismatch: removes
  win.__truongpaper_set_paused(false);
  expect(parentToggle.paused).toBe(true); // NOT replayed
});

it('round-38 #20: NS fakes VERBATIM local names — removeAttributeNS/getNamedItemNS with a PREFIXED name miss (media + <source> twins; src intact, deferred play survives)', async () => {
  const p = page();
  const { win } = p;
  const FOREIGN_NS = 'http://example.com/ns38';
  const runMediaLeg = async (el: InstanceType<typeof p.Media>, op: () => void): Promise<boolean> => {
    win.__truongpaper_set_paused(true);
    await el.play();
    expect(el.paused).toBe(true); // suppressed: deferred intent recorded
    op();
    win.__truongpaper_set_paused(false);
    return el.paused === false; // true = deferred play SURVIVED the op
  };
  // Leg A — media, null-ns PREFIXED remove: 'xlink:src' is a localName
  // VERBATIM miss (never prefix-stripped to 'src'), so the seeded src
  // stays intact and the deferred play survives; getNamedItemNS misses
  // the prefixed name while hitting the true local 'src'.
  const mediaNull = new p.Media();
  mediaNull.setAttribute('src', 'media-kept.mp4');
  expect(mediaNull.attributes.getNamedItemNS(null, 'xlink:src')).toBeNull();
  expect(mediaNull.attributes.getNamedItemNS(null, 'src')).not.toBeNull();
  expect(await runMediaLeg(mediaNull, () => mediaNull.removeAttributeNS(null, 'xlink:src'))).toBe(true);
  expect(mediaNull.src).toBe('media-kept.mp4');
  expect(mediaNull.getAttribute('src')).toBe('media-kept.mp4');
  expect(mediaNull.attributes.getNamedItemNS(null, 'xlink:src')).toBeNull();
  expect(mediaNull.attributes.getNamedItemNS(null, 'src')).not.toBeNull();
  // Leg B — media, FOREIGN-ns prefixed remove: misses the foreign local
  // 'src' too (both the foreign attr and the no-namespace src intact).
  const mediaForeign = new p.Media();
  mediaForeign.setAttribute('src', 'media-nons.mp4');
  mediaForeign.setAttributeNS(FOREIGN_NS, 'src', 'media-foreign.mp4');
  expect(mediaForeign.attributes.getNamedItemNS(FOREIGN_NS, 'xlink:src')).toBeNull();
  expect(mediaForeign.attributes.getNamedItemNS(FOREIGN_NS, 'src')).not.toBeNull();
  expect(await runMediaLeg(mediaForeign, () => mediaForeign.removeAttributeNS(FOREIGN_NS, 'xlink:src'))).toBe(true);
  expect(mediaForeign.src).toBe('media-nons.mp4');
  expect(mediaForeign.getAttributeNS(FOREIGN_NS, 'src')).toBe('media-foreign.mp4');
  expect(mediaForeign.attributes.getNamedItemNS(FOREIGN_NS, 'xlink:src')).toBeNull();
  expect(mediaForeign.attributes.getNamedItemNS(FOREIGN_NS, 'src')).not.toBeNull();
  // Leg C — <source>, foreign PREFIXED remove on the CHILD: the parent
  // media's deferred play survives and both source attrs stay intact.
  const parentForeign = new p.Media();
  const sourceForeign = new p.FakeSourceElement();
  sourceForeign.parentNode = parentForeign;
  sourceForeign.setAttribute('src', 'source-nons.mp4');
  sourceForeign.setAttributeNS(FOREIGN_NS, 'src', 'source-foreign.mp4');
  expect(sourceForeign.attributes.getNamedItemNS(FOREIGN_NS, 'xlink:src')).toBeNull();
  expect(sourceForeign.attributes.getNamedItemNS(FOREIGN_NS, 'src')).not.toBeNull();
  expect(await runMediaLeg(parentForeign, () => sourceForeign.removeAttributeNS(FOREIGN_NS, 'xlink:src'))).toBe(true);
  expect(sourceForeign.src).toBe('source-nons.mp4');
  expect(sourceForeign.getAttributeNS(FOREIGN_NS, 'src')).toBe('source-foreign.mp4');
  expect(sourceForeign.attributes.getNamedItemNS(FOREIGN_NS, 'xlink:src')).toBeNull();
  expect(sourceForeign.attributes.getNamedItemNS(FOREIGN_NS, 'src')).not.toBeNull();
  // Leg D — <source>, null-ns PREFIXED remove: same verbatim miss on the
  // child (parent survives, child src intact).
  const parentNull = new p.Media();
  const sourceNull = new p.FakeSourceElement();
  sourceNull.parentNode = parentNull;
  sourceNull.setAttribute('src', 'source-kept.mp4');
  expect(sourceNull.attributes.getNamedItemNS(null, 'xlink:src')).toBeNull();
  expect(sourceNull.attributes.getNamedItemNS(null, 'src')).not.toBeNull();
  expect(await runMediaLeg(parentNull, () => sourceNull.removeAttributeNS(null, 'xlink:src'))).toBe(true);
  expect(sourceNull.src).toBe('source-kept.mp4');
  expect(sourceNull.attributes.getNamedItemNS(null, 'xlink:src')).toBeNull();
  expect(sourceNull.attributes.getNamedItemNS(null, 'src')).not.toBeNull();
});

it('round-25: toggleAttribute + NamedNodeMap resource resets (media and <source>) discard the deferred play while paused and withdraw detached parks', async () => {
  const p = page();
  const { win, idle, playing } = p;
  // Leg A — media toggleAttribute('src') while paused discards.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  expect(idle.toggleAttribute('src')).toBe(true); // adds src=""
  expect(idle.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg B — media toggleAttribute('srcObject') while paused discards.
  win.__truongpaper_set_paused(true);
  await idle.play();
  idle.toggleAttribute('srcObject');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  // Leg C — <source> toggleAttribute('src') resets its parent media.
  const source = new p.FakeSourceElement();
  source.parentNode = idle;
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  source.toggleAttribute('src');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg D — media attributes.setNamedItem(src node) while paused discards
  // (the map wrap installs at track time, i.e. the deferred play above).
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  const mapNode = new p.FakeAttr('src', 'map-set.mp4');
  const replaced = idle.attributes.setNamedItem(mapNode) as { ownerElement?: unknown } | null;
  expect(mapNode.ownerElement).toBe(idle);
  expect(replaced?.ownerElement).toBeNull(); // the toggle-created node was replaced/detached
  expect(idle.src).toBe('map-set.mp4');
  expect(idle.getAttribute('src')).toBe('map-set.mp4');
  expect(idle.attributes.getNamedItem('src')).toBe(mapNode);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg E — media attributes.removeNamedItem('src') while paused discards.
  win.__truongpaper_set_paused(true);
  await idle.play();
  const removed = idle.attributes.removeNamedItem('src');
  expect(removed).toBe(mapNode);
  expect(mapNode.ownerElement).toBeNull();
  expect(idle.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  // Leg F — media attributes.setNamedItemNS(null, src node) discards.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  idle.attributes.setNamedItemNS(null, new p.FakeAttr('src', 'map-ns-set.mp4'));
  expect(idle.src).toBe('map-ns-set.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg G — media attributes.removeNamedItemNS(null, 'src') discards.
  win.__truongpaper_set_paused(true);
  await idle.play();
  idle.attributes.removeNamedItemNS(null, 'src');
  expect(idle.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  // Leg H — unrelated toggle/map mutations are NOT resource resets.
  win.__truongpaper_set_paused(true);
  await idle.play();
  idle.toggleAttribute('poster');
  idle.attributes.setNamedItem(new p.FakeAttr('poster', 'p.png'));
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // replayed
  // Detached+unpaused twins: a toggle/map reset withdraws the detached park.
  const observer = p.mutationObservers[0];
  const fireRecords = (records: unknown[]) => observer.cb(records as never);
  const parkDetachedResume = async () => {
    await playing.play();
    expect(playing.paused).toBe(false);
    win.__truongpaper_set_paused(true);
    expect(playing.paused).toBe(true);
    playing.isConnected = false;
    fireRecords([{ target: p.root, removedNodes: [playing], addedNodes: [] }]);
    win.__truongpaper_set_paused(false);
    expect(playing.paused).toBe(true); // park kept through thaw
  };
  const reinsert = () => {
    playing.isConnected = true;
    fireRecords([{ target: p.root, addedNodes: [playing], removedNodes: [] }]);
  };
  // Leg I — toggleAttribute('src') while detached+unpaused.
  await parkDetachedResume();
  playing.toggleAttribute('src');
  reinsert();
  expect(playing.paused).toBe(true); // NOT played
  // Leg J — attributes.setNamedItem(src) while detached+unpaused.
  await parkDetachedResume();
  playing.attributes.setNamedItem(new p.FakeAttr('src', 'map-detached.mp4'));
  expect(playing.src).toBe('map-detached.mp4');
  reinsert();
  expect(playing.paused).toBe(true); // NOT played
});

it('round-26: <source> OWN attributes-map resets clear the PARENT deferred play (track-time child discovery via children + querySelectorAll)', async () => {
  const p = page();
  const { win, idle, playing } = p;
  const source = new p.FakeSourceElement();
  source.parentNode = idle;
  idle.children.push(source);
  // Discovery fidelity: the media fake's own 'source' query AND the
  // document-wide 'source' scan (previously returning the media pair)
  // both surface the real <source> child, so wrapChildSourceAttrMaps at
  // track time can wrap source.attributes.
  expect(idle.querySelectorAll('source')).toEqual([source]);
  expect(p.document.querySelectorAll('source')).toEqual([source]);
  // Leg A — ISOLATION (round-27 #14): a FRESH <source> added AFTER the
  // host-pause sweep has already run, then play(). The sweep's
  // pauseMedia(idle) visit (which also installs child-source map wraps)
  // happened BEFORE this source existed, so only the track-time
  // wrapChildSourceAttrMaps inside play()'s trackMedia can have wrapped
  // legASource.attributes — the pauseMedia sweep cannot be the installer
  // here. (The pre-existing `source` child above was present at the
  // sweep, which is exactly the masking this leg removes for its own
  // fresh source.)
  win.__truongpaper_set_paused(true); // sweep runs now, legASource not yet a child
  const legASource = new p.FakeSourceElement();
  legASource.parentNode = idle;
  idle.children.push(legASource);
  expect(idle.querySelectorAll('source')).toContain(legASource);
  await idle.play(); // suppressed play → trackMedia → wrapChildSourceAttrMaps discovers legASource NOW
  await playing.play();
  legASource.attributes.setNamedItem(new p.FakeAttr('src', 'source-map.mp4'));
  expect(legASource.src).toBe('source-map.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  idle.children.splice(idle.children.indexOf(legASource), 1); // Legs B+ use the original source only
  // Seed the original source's src node for Leg B's removal (Leg A used
  // its own fresh source, so this node no longer comes from Leg A).
  source.attributes.setNamedItem(new p.FakeAttr('src', 'source-map.mp4'));
  // Leg B — source.attributes.removeNamedItem('src') while paused.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  source.attributes.removeNamedItem('src');
  expect(source.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg C — source.attributes.setNamedItemNS(null, src node) while paused.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  source.attributes.setNamedItemNS(null, new p.FakeAttr('src', 'source-map-ns.mp4'));
  expect(source.src).toBe('source-map-ns.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Leg D — source.attributes.removeNamedItemNS(null, 'src') while paused.
  win.__truongpaper_set_paused(true);
  await idle.play();
  source.attributes.removeNamedItemNS(null, 'src');
  expect(source.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  // Leg E — an unrelated source map mutation is NOT a resource reset.
  win.__truongpaper_set_paused(true);
  await idle.play();
  source.attributes.setNamedItem(new p.FakeAttr('poster', 'source-poster.png'));
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // replayed
  // Leg F — detached+unpaused: a source map reset withdraws the parent's
  // detached-resume park (reinsertion must not play).
  const source2 = new p.FakeSourceElement();
  source2.parentNode = playing;
  playing.children.push(source2);
  const observer = p.mutationObservers[0];
  const fireRecords = (records: unknown[]) => observer.cb(records as never);
  await playing.play();
  expect(playing.paused).toBe(false);
  win.__truongpaper_set_paused(true);
  expect(playing.paused).toBe(true);
  playing.isConnected = false;
  fireRecords([{ target: p.root, removedNodes: [playing], addedNodes: [] }]);
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(true); // park kept through thaw
  source2.attributes.setNamedItem(new p.FakeAttr('src', 'source-map-detached.mp4'));
  expect(source2.src).toBe('source-map-detached.mp4');
  playing.isConnected = true;
  fireRecords([{ target: p.root, addedNodes: [playing], removedNodes: [] }]);
  expect(playing.paused).toBe(true); // NOT played: park withdrawn by the source map reset
  // Leg G — round-30 #20 REPARENTED source: `source` was wrapped with
  // fallbackParent=idle (its parentNode at wrap time). Moving
  // parentNode to `playing` BEFORE the map mutation must clear PLAYING
  // (the CURRENT parent, resolved at mutation time), not the wrap-time
  // fallback idle. A wrap-time-parent mutant clears idle instead.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  source.parentNode = playing;
  source.attributes.setNamedItem(new p.FakeAttr('src', 'source-reparented.mp4'));
  expect(source.src).toBe('source-reparented.mp4');
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(true); // NOT replayed: current parent cleared
  expect(idle.paused).toBe(false); // replayed: fallback parent NOT cleared
  source.parentNode = idle; // restore for the legs below
  // Leg H — DETACHED source whose wrap-time parent EXISTED: parentNode
  // nulled before the mutation clears NEITHER parent (a removed source
  // must not clear its old parent via the fallback). Only a source that
  // had NO parent at wrap time may use the fallback (Leg I).
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  source.parentNode = null;
  source.attributes.setNamedItem(new p.FakeAttr('src', 'source-detached.mp4'));
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // replayed: detached source cleared nobody
  expect(playing.paused).toBe(false); // replayed (control)
  source.parentNode = idle;
  // Leg I — WRAP-TIME-UNSET fallback: a fresh <source> discovered through
  // idle's child list with parentNode still null at wrap time
  // (parentWasUnset=true) DOES resolve to the wrap-time fallback parent.
  win.__truongpaper_set_paused(true);
  const unsetSource = new p.FakeSourceElement();
  unsetSource.parentNode = null; // no backref at wrap time
  idle.children.push(unsetSource);
  await idle.play(); // track-time wrap discovers it via children, fallback=idle
  await playing.play();
  unsetSource.attributes.setNamedItem(new p.FakeAttr('src', 'source-unset.mp4'));
  expect(unsetSource.src).toBe('source-unset.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed: fallback parent cleared
  expect(playing.paused).toBe(false); // control replayed
  idle.children.splice(idle.children.indexOf(unsetSource), 1);
  // Leg J — NON-MEDIA parent: parentNode moved to a plain non-media
  // object before the mutation resolves to NOBODY (not tracked media,
  // not the fallback) — neither parent is cleared.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  source.parentNode = { tagName: 'DIV', children: [] };
  source.attributes.setNamedItem(new p.FakeAttr('src', 'source-nonmedia.mp4'));
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // replayed
  expect(playing.paused).toBe(false); // replayed (control)
  source.parentNode = idle;
});

it('round-26: detached-parked media animations (own via getAnimations, descendant via querySelectorAll) are rate-synced/paused/resumed; a detached SMIL descendant is paused and rate-stepped', async () => {
  const p = page();
  const { win, playing } = p;
  const observer = p.mutationObservers[0];
  const fireRecords = (records: unknown[]) => observer.cb(records as never);
  // Park `playing` as a detached-resume (removed while host-paused, park
  // kept through the thaw) so collectAnimations/collectSmilSvgs must
  // reach it through their detached-park legs — document.getAnimations()
  // and the document 'svg' query never see this subtree (the svg is NOT
  // pushed to documentSvgs).
  await playing.play();
  win.__truongpaper_set_paused(true);
  playing.isConnected = false;
  fireRecords([{ target: p.root, removedNodes: [playing], addedNodes: [] }]);
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(true); // park kept through thaw
  const ownAnim = {
    id: 'detached-own-anim',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  playing.animations.push(ownAnim);
  const descAnim = {
    id: 'detached-desc-anim',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  const svg = p.makeSvg(3);
  const wrapper = {
    tagName: 'DIV',
    children: [svg, { tagName: 'SPAN', children: [] as unknown[], getAnimations: () => [descAnim] }],
    getAnimations: () => [],
  };
  playing.children.push(wrapper);
  // Rate sync reaches BOTH the parked element's own animations
  // (el.getAnimations()) and its descendants' (el.querySelectorAll('*')).
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(ownAnim.playbackRate).toBe(2);
  expect(descAnim.playbackRate).toBe(2);
  expect(p.animation.playbackRate).toBe(2); // document control
  // Host pause freezes detached animations + the detached SMIL descendant.
  win.__truongpaper_set_paused(true);
  expect(ownAnim.playState).toBe('paused');
  expect(descAnim.playState).toBe('paused');
  expect(svg.pauseCalls).toBe(1);
  expect(svg.animationsPaused()).toBe(true);
  // Thaw resumes them (SMIL at its captured time).
  win.__truongpaper_set_paused(false);
  expect(ownAnim.playState).toBe('running');
  expect(descAnim.playState).toBe('running');
  expect(svg.setTimeCalls).toEqual([3]);
  expect(svg.unpauseCalls).toBe(1);
  // SMIL rate stepper (rate still 2): baseline frame records, next steps
  // the detached descendant by dt*(rate-1) = 0.5.
  p.frame(1000);
  expect(svg.setTimeCalls).toEqual([3]); // baseline: no step yet
  p.frame(1500);
  expect(svg.setTimeCalls.at(-1)).toBeCloseTo(3.5, 10);
});

it('round-36 #24: detached descendant getAnimations THROWS first — good sibling animation still collected (rate-synced, paused, resumed)', async () => {
  const p = page();
  const { win, playing } = p;
  const observer = p.mutationObservers[0];
  const fireRecords = (records: unknown[]) => observer.cb(records as never);
  // Park `playing` detached-resume (same staging as the round-26 leg).
  await playing.play();
  win.__truongpaper_set_paused(true);
  playing.isConnected = false;
  fireRecords([{ target: p.root, removedNodes: [playing], addedNodes: [] }]);
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(true); // park kept through thaw
  const goodAnim = {
    id: 'detached-good-sibling-anim',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  const throwingDesc = {
    tagName: 'SPAN',
    children: [] as unknown[],
    getAnimations: () => { throw new Error('descendant getAnimations unavailable'); },
  };
  const goodDesc = { tagName: 'SPAN', children: [] as unknown[], getAnimations: () => [goodAnim] };
  const wrapper = {
    tagName: 'DIV',
    // Throwing descendant FIRST, good sibling second (walk order).
    children: [throwingDesc, goodDesc],
    getAnimations: () => [],
  };
  playing.children.push(wrapper);
  // Rate sync + host pause must skip the throwing descendant and still
  // reach the good sibling's animation.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(goodAnim.playbackRate).toBe(2); // CONTINUED past the throwing first descendant
  win.__truongpaper_set_paused(true);
  expect(goodAnim.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  expect(goodAnim.playState).toBe('running');
});

it('round-36 #21a: detached SMIL MULTIPLE parked subtrees — both paused/resumed/rate-stepped', async () => {
  const parkDetached = async (p: ReturnType<typeof page>, el: InstanceType<ReturnType<typeof page>['Media']>) => {
    await el.play();
    p.win.__truongpaper_set_paused(true);
    el.isConnected = false;
    p.mutationObservers[0].cb([{ target: p.root, removedNodes: [el], addedNodes: [] }] as never);
    p.win.__truongpaper_set_paused(false);
    expect(el.paused).toBe(true); // detached-resume park kept
    expect(el.isConnected).toBe(false);
  };
  // Leg A — two parked elements, each with its own detached <svg>:
  // BOTH timelines paused at host pause, resumed (initial time) at thaw,
  // and rate-stepped independently.
  {
    const p = page();
    await parkDetached(p, p.playing);
    await parkDetached(p, p.idle);
    const svgA = p.makeSvg(3);
    const svgB = p.makeSvg(7);
    p.playing.children.push({ tagName: 'DIV', children: [svgA], getAnimations: () => [] });
    p.idle.children.push({ tagName: 'DIV', children: [svgB], getAnimations: () => [] });
    p.win.__truongpaper_set_paused(true);
    expect(svgA.pauseCalls).toBe(1);
    expect(svgB.pauseCalls).toBe(1); // CONTINUED into the second parked subtree
    expect(svgA.animationsPaused()).toBe(true);
    expect(svgB.animationsPaused()).toBe(true);
    p.win.__truongpaper_set_paused(false);
    expect(svgA.setTimeCalls).toEqual([3]);
    expect(svgB.setTimeCalls).toEqual([7]);
    expect(svgA.unpauseCalls).toBe(1);
    expect(svgB.unpauseCalls).toBe(1);
    // Rate stepping reaches both detached timelines (rate 2, dt 500ms → +0.5).
    p.win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
    p.frame(1000);
    p.frame(1500);
    expect(svgA.setTimeCalls.at(-1)).toBeCloseTo(3.5, 10);
    expect(svgB.setTimeCalls.at(-1)).toBeCloseTo(7.5, 10);
  }
});

it('round-36 #21b: detached SMIL querySelectorAll(svg) THROW on first parked — later parked svg still paused (per-element guard)', async () => {
  const parkDetached = async (p: ReturnType<typeof page>, el: InstanceType<ReturnType<typeof page>['Media']>) => {
    await el.play();
    p.win.__truongpaper_set_paused(true);
    el.isConnected = false;
    p.mutationObservers[0].cb([{ target: p.root, removedNodes: [el], addedNodes: [] }] as never);
    p.win.__truongpaper_set_paused(false);
    expect(el.paused).toBe(true); // detached-resume park kept
    expect(el.isConnected).toBe(false);
  };
  // Leg B — FIRST parked element's querySelectorAll('svg') THROWS during
  // collectSmilSvgs: the later parked element's svg must still be paused.
  {
    const p = page();
    await parkDetached(p, p.playing);
    await parkDetached(p, p.idle);
    const svgGood = p.makeSvg(5);
    p.idle.children.push({ tagName: 'DIV', children: [svgGood], getAnimations: () => [] });
    const realQsa = p.playing.querySelectorAll.bind(p.playing);
    p.playing.querySelectorAll = (selector?: string) => {
      if (selector === 'svg') throw new Error('parked svg query unavailable');
      return realQsa(selector);
    };
    expect(() => p.win.__truongpaper_set_paused(true)).not.toThrow();
    expect(svgGood.pauseCalls).toBe(1); // CONTINUED past the throwing first parked query
    expect(svgGood.animationsPaused()).toBe(true);
    p.win.__truongpaper_set_paused(false);
    expect(svgGood.setTimeCalls).toEqual([5]);
    expect(svgGood.unpauseCalls).toBe(1);
  }
});

it('round-36 #21c: per-SVG pauseAnimations THROW — throwing sibling skipped, good sibling paused/resumed', async () => {
  // Leg C — per-SVG pauseAnimations THROW: the throwing svg is skipped
  // (never recorded), the good sibling is still paused + resumed.
  {
    const p = page();
    const badSvg = p.makeSvg(2);
    (badSvg as unknown as Record<string, unknown>).pauseAnimations = () => { throw new Error('pauseAnimations unavailable'); };
    const goodSvg = p.makeSvg(9);
    p.documentSvgs.push(badSvg, goodSvg);
    expect(() => p.win.__truongpaper_set_paused(true)).not.toThrow();
    expect(goodSvg.pauseCalls).toBe(1); // CONTINUED past the throwing sibling
    expect(goodSvg.animationsPaused()).toBe(true);
    p.win.__truongpaper_set_paused(false);
    expect(goodSvg.setTimeCalls).toEqual([9]);
    expect(goodSvg.unpauseCalls).toBe(1);
    expect(badSvg.unpauseCalls).toBe(1); // round-53: recorded BEFORE native pause → resumed at thaw despite the throw
  }
});

it('round-26: map-wrap install sites — pauseMedia (sweep-only, never play()-tracked) and dropRemovedMediaNodes (removed while paused/playing)', async () => {
  // Leg A (pauseMedia site): `idle` is natively playing WITHOUT ever
  // going through the wrapped play()/trackMedia, so its OWN attributes
  // map is unwrapped until the host-pause document sweep's pauseMedia
  // installs the wrap. A map-form src reset while paused must then
  // discard its sweep-recorded deferred play.
  const p = page();
  const { win, idle, playing } = p;
  idle.paused = false; // native playing state, no play() call, no tracking
  await playing.play(); // control: properly play()-tracked
  win.__truongpaper_set_paused(true); // sweep pauseMedia(idle) records intent + wraps its map
  expect(idle.paused).toBe(true);
  idle.attributes.setNamedItem(new p.FakeAttr('src', 'sweep-map.mp4'));
  expect(idle.src).toBe('sweep-map.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed: only the pauseMedia-installed map wrap could clear
  expect(playing.paused).toBe(false); // control replayed

  // Leg B (dropRemovedMediaNodes site): a never-tracked, natively-playing
  // element removed from the document parks was-playing AND gets its map
  // wrapped by the removal leg. A map reset while detached withdraws the
  // park; the control twin (same removal, no reset) replays on reinsert.
  const q = page();
  const qObserver = q.mutationObservers[0];
  const qFire = (records: unknown[]) => qObserver.cb(records as never);
  // Control — removal park restored on reinsertion plays.
  q.playing.paused = false;
  q.playing.isConnected = false;
  qFire([{ target: q.root, removedNodes: [q.playing], addedNodes: [] }]);
  q.playing.paused = true; // fixture: make the replay observable
  q.playing.isConnected = true;
  qFire([{ target: q.root, addedNodes: [q.playing], removedNodes: [] }]);
  expect(q.playing.paused).toBe(false); // replayed via the detached-playing park
  // Subject — same removal, then a map-form src reset while detached.
  q.idle.paused = false;
  q.idle.isConnected = false;
  qFire([{ target: q.root, removedNodes: [q.idle], addedNodes: [] }]);
  q.idle.attributes.setNamedItem(new q.FakeAttr('src', 'removed-map.mp4'));
  expect(q.idle.src).toBe('removed-map.mp4');
  q.idle.paused = true; // fixture: make any replay observable
  q.idle.isConnected = true;
  qFire([{ target: q.root, addedNodes: [q.idle], removedNodes: [] }]);
  expect(q.idle.paused).toBe(true); // NOT played: park withdrawn by the dropRemoved-installed map wrap
});

it('round-29 #15: pauseMedia emptied leg — a never-trackMedia sweep-only element\'s emptied reset withdraws its sweep-recorded intent', async () => {
  // Subject: `idle` is natively playing WITHOUT ever going through the
  // wrapped play()/trackMedia (its intent is recorded ONLY by the
  // host-pause sweep's pauseMedia). The emptied listener pauseMedia
  // ensures must withdraw that sweep intent on a resource reset.
  const p = page();
  const { win, idle, playing } = p;
  idle.paused = false; // native playing state, no play() call, no tracking
  await playing.play(); // control: properly play()-tracked
  win.__truongpaper_set_paused(true); // sweep pauseMedia(idle) records intent + wires emptied
  expect(idle.paused).toBe(true);
  expect(playing.paused).toBe(true);
  idle.dispatchEvent(new Event('emptied'));
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed: emptied withdrew the sweep intent
  expect(playing.paused).toBe(false); // control replayed
  // Control twin: identical sweep-only setup WITHOUT the emptied DOES
  // replay — proving the intent existed and only the emptied withdrew it.
  const q = page();
  q.idle.paused = false;
  await q.playing.play();
  q.win.__truongpaper_set_paused(true);
  expect(q.idle.paused).toBe(true);
  q.win.__truongpaper_set_paused(false);
  expect(q.idle.paused).toBe(false); // replayed via the sweep-recorded intent
  expect(q.playing.paused).toBe(false);
});

it('round-26: string-form setAttribute updates the attached Attr node WITHOUT its JS setter, so only the media/source string-set wraps clear', async () => {
  const p = page();
  const { win, idle, playing } = p;
  // Media leg: attach a src Attr node for real, defer a play, then a
  // STRING-form set. The fake's native setter updates the node's backing
  // store directly (no Attr.prototype setter dispatch), so if the
  // media-prototype setAttribute wrap were deleted nothing would clear
  // the deferred play and the thaw would replay.
  const mediaAttr = new p.FakeAttr('src', 'media-old.mp4');
  idle.setAttributeNode(mediaAttr);
  expect(mediaAttr.ownerElement).toBe(idle);
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  idle.setAttribute('src', 'media-string.mp4');
  expect(idle.src).toBe('media-string.mp4');
  expect(mediaAttr.value).toBe('media-string.mp4'); // same node, updated in place
  expect(idle.attributes.getNamedItem('src')).toBe(mediaAttr);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // <source> leg: same shape on the source element — only the
  // source-prototype setAttribute wrap can clear the parent here.
  const source = new p.FakeSourceElement();
  source.parentNode = idle;
  const sourceAttr = new p.FakeAttr('src', 'source-old.mp4');
  source.setAttributeNode(sourceAttr);
  expect(sourceAttr.ownerElement).toBe(source);
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  source.setAttribute('src', 'source-string.mp4');
  expect(source.src).toBe('source-string.mp4');
  expect(sourceAttr.value).toBe('source-string.mp4');
  expect(source.attributes.getNamedItem('src')).toBe(sourceAttr);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
  // Media NS leg (null namespace = default): setAttributeNS string form
  // likewise bypasses the Attr setter; only the media NS wrap clears.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  idle.setAttributeNS(null, 'src', 'media-ns-string.mp4');
  expect(idle.src).toBe('media-ns-string.mp4');
  expect(mediaAttr.value).toBe('media-ns-string.mp4');
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed
  expect(playing.paused).toBe(false); // control replayed
});

it('round-33: stale-budget spare — prior drain naming the element → append <source> → play() BEFORE the observer callback → thaw replays (post-append intent spared by the drain baseline)', async () => {
  const p = page();
  const { win, idle, playing } = p;
  const observer = p.mutationObservers[0];
  // Phase A — the spare: a PRIOR drain names idle as a record target
  // (a record with no <source> legs), baselining idle's intent gen at
  // drain end. A <source> is then appended and play() is issued for
  // the new resource BEFORE the observer callback runs — by callback
  // entry the play is indistinguishable from a pre-append play by
  // generation alone, so only the drain-baseline budget can spare it.
  // (The appended node is deliberately NOT pushed into idle.children:
  // the play-time <source> snapshot walks children/query, so leaving
  // it out keeps the baseline as the only spare path under test.)
  win.__truongpaper_set_paused(true);
  await idle.play(); // deferred intent gen1 (pre-append)
  await playing.play(); // control
  observer.cb([{ target: idle, addedNodes: [], removedNodes: [] }] as never); // prior drain naming idle
  const appended = new p.FakeSourceElement();
  appended.parentNode = idle;
  await idle.play(); // post-append play BEFORE the observer callback (gen2)
  expect(idle.paused).toBe(true); // still suppressed while paused
  observer.cb([{ target: idle, addedNodes: [appended], removedNodes: [] }] as never);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // SURVIVED: post-append play replayed at thaw
  expect(playing.paused).toBe(false); // control replayed
  // Phase B — control (no spare): same shape but NO play() between the
  // append and the callback — the intent gen equals the drain baseline,
  // so the append leg schedules its clear and the thaw must NOT replay.
  win.__truongpaper_set_paused(true);
  await idle.play(); // intent genN (the appended resource from phase A is current)
  observer.cb([{ target: idle, addedNodes: [], removedNodes: [] }] as never); // re-baseline at genN
  const appended2 = new p.FakeSourceElement();
  appended2.parentNode = idle;
  observer.cb([{ target: idle, addedNodes: [appended2], removedNodes: [] }] as never); // append leg, no intervening play
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed: gen == baseline, no spare
});

it('round-34: play-time source fingerprint POSITIVE — source in children AT play(), append+play before callback, NO prior drain → thaw replays', async () => {
  const p = page();
  const { win, idle, playing } = p;
  const observer = p.mutationObservers[0];
  // POSITIVE: the appended <source> is in idle.children when play()
  // records the deferred intent, so the play-time snapshot contains
  // it. NO prior drain names idle (lastObserverDrainGen stays -1), so
  // the drain-baseline spare of the round-33 leg above cannot fire —
  // only the play-time fingerprint spare spares this post-append play.
  const appended = new p.FakeSourceElement();
  appended.parentNode = idle;
  idle.children.push(appended);
  win.__truongpaper_set_paused(true);
  await playing.play(); // control
  await idle.play(); // post-append play, snapshot includes `appended`
  expect(idle.paused).toBe(true); // still suppressed while paused
  observer.cb([{ target: idle, addedNodes: [appended], removedNodes: [] }] as never);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // SURVIVED via the play-time fingerprint: replayed at thaw
  expect(playing.paused).toBe(false); // control replayed
  // CONTROL: play() issued BEFORE the source enters children (snapshot
  // misses it) — the same-shaped callback must DISCARD, so a blanket
  // spare for every append leg would fail here.
  const stray = new p.Media();
  stray.tagName = 'VIDEO';
  win.__truongpaper_set_paused(true);
  await stray.play(); // snapshot empty: no fingerprint cover
  const late = new p.FakeSourceElement();
  late.parentNode = stray;
  stray.children.push(late);
  observer.cb([{ target: stray, addedNodes: [late], removedNodes: [] }] as never);
  win.__truongpaper_set_paused(false);
  expect(stray.paused).toBe(true); // NOT replayed: no fingerprint spare
});

it('round-33: removeAttributeNodeNS ABSENT legs (media + <source>) throw but the deferred intent SURVIVES; getAttributeNodeNS fake + arg-order pin', async () => {
  const p = page();
  const { win } = p;
  const FOREIGN_NS = 'http://example.com/ns';
  // Leg 1 — media ABSENT (null ns): the node probe (getAttributeNodeNS)
  // reads null, so no pre-native clear; the native call then THROWS
  // (not associated) and the deferred play survives to replay at thaw.
  const absent = new p.Media();
  absent.tagName = 'VIDEO';
  expect(absent.getAttributeNodeNS(null, 'src')).toBeNull();
  win.__truongpaper_set_paused(true);
  await absent.play();
  expect(absent.paused).toBe(true); // suppressed: intent recorded
  expect(() => absent.removeAttributeNodeNS(null, 'src')).toThrow(/not associated/);
  win.__truongpaper_set_paused(false);
  expect(absent.paused).toBe(false); // SURVIVED the throwing no-op removal
  // Leg 2 — media FOREIGN-absent: a no-namespace src node is present,
  // but the (foreign, src) node is not — probe misses per-namespace,
  // native throws, intent survives, and the no-namespace src is
  // untouched.
  const foreignAbsent = new p.Media();
  foreignAbsent.tagName = 'VIDEO';
  const noNsNode = { name: 'src', value: 'no-ns-node.mp4' };
  foreignAbsent.setAttributeNodeNS(null, noNsNode);
  expect(foreignAbsent.getAttributeNodeNS(null, 'src')).toBe(noNsNode);
  expect(foreignAbsent.getAttributeNodeNS(FOREIGN_NS, 'src')).toBeNull();
  win.__truongpaper_set_paused(true);
  await foreignAbsent.play();
  expect(() => foreignAbsent.removeAttributeNodeNS(FOREIGN_NS, 'src')).toThrow(/not associated/);
  win.__truongpaper_set_paused(false);
  expect(foreignAbsent.paused).toBe(false); // SURVIVED
  expect(foreignAbsent.getAttribute('src')).toBe('no-ns-node.mp4'); // untouched
  // Leg 3 — media foreign PRESENT (control): the (namespace, name)
  // probe hits the seeded node, the removal discards, and the swapped
  // probe args miss — pinning the fake's (namespace, name) order.
  const foreignPresent = new p.Media();
  foreignPresent.tagName = 'VIDEO';
  const foreignNode = { name: 'src', value: 'foreign-node.mp4', namespace: FOREIGN_NS };
  foreignPresent.setAttributeNodeNS(FOREIGN_NS, foreignNode);
  expect(foreignPresent.getAttributeNodeNS(FOREIGN_NS, 'src')).toBe(foreignNode); // identity
  expect(foreignPresent.getAttributeNodeNS('src', FOREIGN_NS)).toBeNull(); // swapped args miss
  win.__truongpaper_set_paused(true);
  await foreignPresent.play();
  foreignPresent.removeAttributeNodeNS(FOREIGN_NS, 'src');
  win.__truongpaper_set_paused(false);
  expect(foreignPresent.paused).toBe(true); // NOT replayed: present removal discarded
  expect(foreignPresent.getAttributeNodeNS(FOREIGN_NS, 'src')).toBeNull();
  // Leg 4 — <source> ABSENT: the PARENT's deferred play survives the
  // throwing no-op removal on the child (probe reads null on the child).
  const parent = new p.Media();
  parent.tagName = 'VIDEO';
  const absentSource = new p.FakeSourceElement();
  absentSource.parentNode = parent;
  expect(absentSource.getAttributeNodeNS(null, 'src')).toBeNull();
  win.__truongpaper_set_paused(true);
  await parent.play();
  expect(parent.paused).toBe(true);
  expect(() => absentSource.removeAttributeNodeNS(null, 'src')).toThrow(/not associated/);
  win.__truongpaper_set_paused(false);
  expect(parent.paused).toBe(false); // SURVIVED
  // Leg 5 — <source> PRESENT (control): seeded node → parent intent
  // discarded by the child's removal.
  const parent2 = new p.Media();
  parent2.tagName = 'VIDEO';
  const presentSource = new p.FakeSourceElement();
  presentSource.parentNode = parent2;
  const childNode = { name: 'src', value: 'child-node-ns.mp4' };
  presentSource.setAttributeNodeNS(null, childNode);
  expect(presentSource.getAttributeNodeNS(null, 'src')).toBe(childNode);
  win.__truongpaper_set_paused(true);
  await parent2.play();
  presentSource.removeAttributeNodeNS(null, 'src');
  win.__truongpaper_set_paused(false);
  expect(parent2.paused).toBe(true); // NOT replayed: present child removal discarded
  // Leg 6 — media STRING-seeded PRESENT (round-34): setAttribute('src')
  // created an attached Attr node, so the node probe sees present: the
  // removal is associated (no throw) and DISCARDS the deferred intent.
  const stringSeeded = new p.Media();
  stringSeeded.tagName = 'VIDEO';
  stringSeeded.setAttribute('src', 'string-seeded.mp4');
  const seededNode = stringSeeded.getAttributeNodeNS(null, 'src') as { name: string; value: string; ownerElement?: unknown } | null;
  expect(seededNode).not.toBeNull();
  expect(seededNode).toMatchObject({ name: 'src', value: 'string-seeded.mp4' });
  expect(seededNode!.ownerElement).toBe(stringSeeded);
  win.__truongpaper_set_paused(true);
  await stringSeeded.play();
  expect(stringSeeded.paused).toBe(true);
  expect(() => stringSeeded.removeAttributeNodeNS(null, 'src')).not.toThrow();
  win.__truongpaper_set_paused(false);
  expect(stringSeeded.paused).toBe(true); // NOT replayed: string-seeded present removal discarded
  expect(stringSeeded.getAttributeNodeNS(null, 'src')).toBeNull();
  expect(stringSeeded.src).toBe('');
  // Leg 7 — <source> STRING-seeded PRESENT (round-34 twin): the child's
  // string set created its Attr node, so the parent's discarding
  // removal resolves through the probe instead of throwing absent.
  const parent3 = new p.Media();
  parent3.tagName = 'VIDEO';
  const stringSource = new p.FakeSourceElement();
  stringSource.parentNode = parent3;
  parent3.children.push(stringSource);
  stringSource.setAttribute('src', 'string-seeded-source.mp4');
  const seededChildNode = stringSource.getAttributeNodeNS(null, 'src') as { name: string; value: string; ownerElement?: unknown } | null;
  expect(seededChildNode).not.toBeNull();
  expect(seededChildNode!.ownerElement).toBe(stringSource);
  win.__truongpaper_set_paused(true);
  await parent3.play();
  expect(parent3.paused).toBe(true);
  expect(() => stringSource.removeAttributeNodeNS(null, 'src')).not.toThrow();
  win.__truongpaper_set_paused(false);
  expect(parent3.paused).toBe(true); // NOT replayed: string-seeded present child removal discarded
});

it('round-37 #21: PREFIXED local names are VERBATIM for get/removeAttributeNodeNS + map removeNamedItemNS — prefixed removal misses/throws and the deferred intent SURVIVES (media + <source>)', async () => {
  const p = page();
  const { win } = p;
  const FOREIGN_NS = 'http://example.com/ns';
  // Leg 1 — media FOREIGN prefixed: the stored local name is 'src'; a
  // prefixed probe/removal ('xlink:src') MISSES it (verbatim), the native
  // removal THROWS, and the deferred play survives to thaw. (The old
  // prefix-stripping fake hit 'src', discarded intent, and removed.)
  const foreign = new p.Media();
  foreign.tagName = 'VIDEO';
  const foreignNode = { name: 'src', value: 'foreign-verbatim.mp4', namespace: FOREIGN_NS };
  foreign.setAttributeNodeNS(FOREIGN_NS, foreignNode);
  expect(foreign.getAttributeNodeNS(FOREIGN_NS, 'src')).toBe(foreignNode); // verbatim hit (control)
  expect(foreign.getAttributeNodeNS(FOREIGN_NS, 'xlink:src')).toBeNull(); // prefixed MISS
  win.__truongpaper_set_paused(true);
  await foreign.play();
  expect(foreign.paused).toBe(true);
  expect(() => foreign.removeAttributeNodeNS(FOREIGN_NS, 'xlink:src')).toThrow(/not associated/);
  win.__truongpaper_set_paused(false);
  expect(foreign.paused).toBe(false); // SURVIVED the prefixed throwing removal
  expect(foreign.getAttributeNodeNS(FOREIGN_NS, 'src')).toBe(foreignNode); // untouched
  // Control: the VERBATIM local removal discards as usual.
  win.__truongpaper_set_paused(true);
  await foreign.play();
  expect(foreign.paused).toBe(true);
  foreign.removeAttributeNodeNS(FOREIGN_NS, 'src');
  win.__truongpaper_set_paused(false);
  expect(foreign.paused).toBe(true); // NOT replayed: verbatim present removal discarded
  // Leg 2 — media NULL-ns prefixed: string-seeded 'src' is missed by the
  // prefixed node probe/removal (throws), intent survives, src intact.
  const plain = new p.Media();
  plain.tagName = 'VIDEO';
  plain.setAttribute('src', 'plain-verbatim.mp4');
  expect(plain.getAttributeNodeNS(null, 'src')).not.toBeNull();
  expect(plain.getAttributeNodeNS(null, 'xlink:src')).toBeNull();
  win.__truongpaper_set_paused(true);
  await plain.play();
  expect(() => plain.removeAttributeNodeNS(null, 'xlink:src')).toThrow(/not associated/);
  win.__truongpaper_set_paused(false);
  expect(plain.paused).toBe(false); // SURVIVED
  expect(plain.src).toBe('plain-verbatim.mp4');
  // Leg 3 — <source> prefixed (null ns): the PARENT's deferred play
  // survives the child's prefixed throwing removal; verbatim src intact.
  const parent = new p.Media();
  parent.tagName = 'VIDEO';
  const child = new p.FakeSourceElement();
  child.parentNode = parent;
  parent.children.push(child);
  child.setAttribute('src', 'child-verbatim.mp4');
  expect(child.getAttributeNodeNS(null, 'xlink:src')).toBeNull();
  win.__truongpaper_set_paused(true);
  await parent.play();
  expect(parent.paused).toBe(true);
  expect(() => child.removeAttributeNodeNS(null, 'xlink:src')).toThrow(/not associated/);
  win.__truongpaper_set_paused(false);
  expect(parent.paused).toBe(false); // SURVIVED
  expect(child.src).toBe('child-verbatim.mp4');
  // Leg 4 — MAP removeNamedItemNS prefixed (foreign + null): both miss
  // verbatim, throw not-found, and the deferred intent survives (the map
  // wrap clears only after a SUCCESSFUL native remove).
  const mapped = new p.Media();
  mapped.tagName = 'VIDEO';
  const mapForeignNode = new p.FakeAttr('src', 'map-foreign-verbatim.mp4', FOREIGN_NS);
  mapped.attributes.setNamedItemNS(FOREIGN_NS, mapForeignNode);
  win.__truongpaper_set_paused(true);
  await mapped.play();
  expect(mapped.paused).toBe(true);
  expect(() => mapped.attributes.removeNamedItemNS(FOREIGN_NS, 'xlink:src')).toThrow(/not found/);
  win.__truongpaper_set_paused(false);
  expect(mapped.paused).toBe(false); // SURVIVED
  expect(mapped.attributes.getNamedItemNS(FOREIGN_NS, 'src')).toBe(mapForeignNode);
  // Null-ns map prefixed twin.
  const mappedNull = new p.Media();
  mappedNull.tagName = 'VIDEO';
  mappedNull.setAttribute('src', 'map-null-verbatim.mp4');
  win.__truongpaper_set_paused(true);
  await mappedNull.play();
  expect(() => mappedNull.attributes.removeNamedItemNS(null, 'xlink:src')).toThrow(/not found/);
  win.__truongpaper_set_paused(false);
  expect(mappedNull.paused).toBe(false); // SURVIVED
  expect(mappedNull.src).toBe('map-null-verbatim.mp4');
  // Leg 5 — <source> MAP prefixed: parent intent survives the child's
  // prefixed map removal throw.
  const parent2 = new p.Media();
  parent2.tagName = 'VIDEO';
  const child2 = new p.FakeSourceElement();
  child2.parentNode = parent2;
  parent2.children.push(child2);
  child2.attributes.setNamedItem(new p.FakeAttr('src', 'child-map-verbatim.mp4'));
  win.__truongpaper_set_paused(true);
  await parent2.play();
  expect(parent2.paused).toBe(true);
  expect(() => child2.attributes.removeNamedItemNS(null, 'xlink:src')).toThrow(/not found/);
  win.__truongpaper_set_paused(false);
  expect(parent2.paused).toBe(false); // SURVIVED
  expect(child2.src).toBe('child-map-verbatim.mp4');
});

it('round-33: NamedNodeMap ABSENT remove legs throw but the deferred intent SURVIVES (media + <source> maps; remove legs clear only after a successful native remove)', async () => {
  const p = page();
  const { win } = p;
  // Leg 1 — media attributes.removeNamedItem('src') ABSENT: the native
  // map remove throws NotFoundError; the wrap clears only AFTER a
  // successful native remove, so the deferred play survives.
  const absent = new p.Media();
  absent.tagName = 'VIDEO';
  win.__truongpaper_set_paused(true);
  await absent.play();
  expect(absent.paused).toBe(true);
  expect(() => absent.attributes.removeNamedItem('src')).toThrow(/not found/);
  win.__truongpaper_set_paused(false);
  expect(absent.paused).toBe(false); // SURVIVED the throwing no-op map removal
  // Leg 2 — media attributes.removeNamedItemNS(null, 'src') ABSENT: same.
  const absentNs = new p.Media();
  absentNs.tagName = 'VIDEO';
  win.__truongpaper_set_paused(true);
  await absentNs.play();
  expect(() => absentNs.attributes.removeNamedItemNS(null, 'src')).toThrow(/not found/);
  win.__truongpaper_set_paused(false);
  expect(absentNs.paused).toBe(false); // SURVIVED
  // Leg 3 — <source> OWN map absent remove: the PARENT's intent
  // survives the child's throwing map removal (the source must be a
  // tracked child for its map wrap to exist — children.push + play()).
  const parent = new p.Media();
  parent.tagName = 'VIDEO';
  const absentSource = new p.FakeSourceElement();
  absentSource.parentNode = parent;
  parent.children.push(absentSource);
  win.__truongpaper_set_paused(true);
  await parent.play(); // trackMedia wraps the child's own attributes map
  expect(parent.paused).toBe(true);
  expect(() => absentSource.attributes.removeNamedItem('src')).toThrow(/not found/);
  win.__truongpaper_set_paused(false);
  expect(parent.paused).toBe(false); // SURVIVED
  // Leg 4 — <source> map PRESENT control: seeded node removes for real
  // and discards the parent intent (the after-native clear lands).
  const parent2 = new p.Media();
  parent2.tagName = 'VIDEO';
  const presentSource = new p.FakeSourceElement();
  presentSource.parentNode = parent2;
  parent2.children.push(presentSource);
  presentSource.attributes.setNamedItem(new p.FakeAttr('src', 'map-present.mp4'));
  win.__truongpaper_set_paused(true);
  await parent2.play();
  presentSource.attributes.removeNamedItem('src');
  expect(presentSource.src).toBe('');
  win.__truongpaper_set_paused(false);
  expect(parent2.paused).toBe(true); // NOT replayed: present map removal discarded
});

it('round-33: drain-ordering UNPAUSED leg — QUEUED records (reinsert+swap, same batch) drained via the prune drain while unpaused do not replay the swapped element', async () => {
  const p = page();
  const { win, playing } = p;
  // Park `playing` as a detached-resume (was playing, removed while
  // paused, thawed while still detached so the park survives unpaused).
  await playing.play();
  expect(playing.paused).toBe(false);
  win.__truongpaper_set_paused(true);
  expect(playing.paused).toBe(true);
  playing.isConnected = false;
  p.mutationObservers[0].cb([{ target: p.root, removedNodes: [playing], addedNodes: [] }] as never);
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(true); // park kept through the detached thaw
  // QUEUE (do not deliver) the same-batch records: reinsert FIRST,
  // <source> swap SECOND. Then trigger the PRUNE DRAIN with an empty
  // callback — drainRecords must run the batch's <source>-reset legs
  // BEFORE its reattach leg, so the pending clear flushes (withdrawing
  // the park) before the reinsertion can natively play the swapped
  // resource while unpaused. Sequential per-record processing would
  // reattach+play on the first record and clear only afterwards.
  const swappedSource = new p.FakeSourceElement();
  swappedSource.parentNode = playing;
  playing.isConnected = true;
  p.mutationObservers[0].queuedRecords.push(
    { target: p.root, addedNodes: [playing], removedNodes: [] },
    { target: playing, addedNodes: [swappedSource], removedNodes: [] },
  );
  p.mutationObservers[0].cb([]);
  expect(p.mutationObservers[0].queuedRecords).toHaveLength(0); // drained, not discarded
  expect(playing.paused).toBe(true); // NOT replayed swapped: drain source-leg won the ordering
  // Control: the identical park flow with a QUEUED reinsert-only batch
  // DOES resume on the drain while unpaused — so the leg above is the
  // swap's ordering doing, not a broken queued-reinsert path.
  await playing.play();
  expect(playing.paused).toBe(false);
  win.__truongpaper_set_paused(true);
  expect(playing.paused).toBe(true);
  playing.isConnected = false;
  p.mutationObservers[0].cb([{ target: p.root, removedNodes: [playing], addedNodes: [] }] as never);
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(true);
  playing.isConnected = true;
  p.mutationObservers[0].queuedRecords.push({ target: p.root, addedNodes: [playing], removedNodes: [] });
  p.mutationObservers[0].cb([]);
  expect(p.mutationObservers[0].queuedRecords).toHaveLength(0);
  expect(playing.paused).toBe(false); // replayed on the queued reinsert drain
});

it('round-34: DIRECT callback multi-record [insertion-before-removal] — interleave + prune-after keeps the final removal park', async () => {
  const p = page();
  const { playing } = p;
  const observer = p.mutationObservers[0];
  // Natively playing, finally detached, and NO park yet (no removal
  // record has run). Delivered DIRECTLY via the observer callback —
  // contrast the queued cb([]) prune-drain leg above, which never
  // exercises this callback's own interleave/prune-after ordering.
  playing.paused = false;
  playing.isConnected = false;
  observer.cb([
    { target: p.root, addedNodes: [playing], removedNodes: [] }, // stale insertion FIRST
    { target: p.root, addedNodes: [], removedNodes: [playing] }, // final removal SECOND
  ] as never);
  // Interleave: rec1's restore is a no-op (nothing parked yet), rec2's
  // drop parks was-playing; the prune-after backstop then runs against
  // the just-parked element and must leave it parked while detached.
  // A drops-then-restores batching would instead let rec1's restore
  // (isConnected false) unpark the park rec2 just created.
  expect(playing.paused).toBe(false); // native was-playing state untouched by the park
  // The surviving park is observable on a genuine reinsertion (fixture
  // flip makes the replay visible, cf. the map-wrap park legs):
  playing.paused = true;
  playing.isConnected = true;
  observer.cb([{ target: p.root, addedNodes: [playing], removedNodes: [] }] as never);
  expect(playing.paused).toBe(false); // replayed via the surviving park: final removal was the last word
});

it('round-33: pause-sweep THROW legs — a throwing document query / getAnimations does not abort the rest of the sweep', async () => {
  // Leg 1 — document.querySelectorAll('video, audio') THROWS during the
  // pause sweep: activeMedia media are paused before the query, and
  // the guarded query must not skip pauseAnimations after it — the
  // document animation is still frozen, and the sweep does not throw.
  const p1 = page();
  await p1.playing.play();
  await p1.idle.play();
  expect(p1.animation.playState).toBe('running');
  const realQuery = p1.document.querySelectorAll;
  p1.document.querySelectorAll = (selector?: string) => {
    if (selector === 'video, audio') throw new Error('querySelectorAll unavailable');
    return realQuery(selector);
  };
  expect(() => p1.win.__truongpaper_set_paused(true)).not.toThrow();
  expect(p1.playing.paused).toBe(true); // activeMedia sweep (pre-query) landed
  expect(p1.idle.paused).toBe(true);
  expect(p1.animation.playState).toBe('paused'); // CONTINUED past the throwing query
  p1.document.querySelectorAll = realQuery;
  p1.win.__truongpaper_set_paused(false);
  expect(p1.animation.playState).toBe('running'); // thaw replays normally
  expect(p1.playing.paused).toBe(false);
  // Leg 2 — document.getAnimations() THROWS during collection: the
  // shadow-root leg of collectAnimations still runs (its animations
  // are frozen), the doc-only animation is honestly unreachable while
  // its source throws, and the sweep does not throw.
  const p2 = page(true, { withPreExistingShadow: true });
  const shadowAnim = {
    id: 'shadow-throw-leg',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  p2.preShadow!.animations.push(shadowAnim);
  const realGetAnimations = p2.document.getAnimations;
  p2.document.getAnimations = () => { throw new Error('getAnimations unavailable'); };
  expect(() => p2.win.__truongpaper_set_paused(true)).not.toThrow();
  expect(shadowAnim.playState).toBe('paused'); // CONTINUED into the shadow leg
  expect(p2.animation.playState).toBe('running'); // doc source threw: honestly unreached
  p2.document.getAnimations = realGetAnimations;
  p2.win.__truongpaper_set_paused(false);
  expect(shadowAnim.playState).toBe('running'); // thaw replays the shadow leg
  // Leg 3 — a wired shadow root's getAnimations() THROWS: collection
  // continues to the detached/document legs — the document animation
  // is still frozen and the sweep does not throw.
  const p3 = page(true, { withPreExistingShadow: true });
  const throwingRoot = p3.preShadow!;
  throwingRoot.getAnimations = () => { throw new Error('shadow getAnimations unavailable'); };
  expect(p3.animation.playState).toBe('running');
  expect(() => p3.win.__truongpaper_set_paused(true)).not.toThrow();
  expect(p3.animation.playState).toBe('paused'); // CONTINUED past the throwing shadow root
  p3.win.__truongpaper_set_paused(false);
  expect(p3.animation.playState).toBe('running');
  // Leg 4 (round-35) — a per-element pauseMedia THROW in the DOCUMENT-QUERY
  // leg: a queried element whose `paused` GETTER throws must not skip the
  // REMAINING queried media (per-element guard around pauseMedia). The
  // throwing element is reached ONLY via the query (never tracked/played,
  // so it is not in the unguarded activeMedia loop ahead of it), and a
  // good queried element queued AFTER it must still be paused + replayed.
  const p4 = page();
  await p4.playing.play();
  await p4.idle.play();
  const throwingPaused = new p4.Media();
  throwingPaused.tagName = 'VIDEO';
  Object.defineProperty(throwingPaused, 'paused', {
    configurable: true,
    get: () => { throw new Error('paused getter exploded'); },
  });
  const remaining = new p4.Media();
  remaining.tagName = 'VIDEO';
  remaining.paused = false; // natively playing, reached only via the query
  const realQuery4 = p4.document.querySelectorAll;
  p4.document.querySelectorAll = (selector?: string) => {
    if (selector === 'video, audio') return [throwingPaused, remaining, p4.playing, p4.idle];
    return realQuery4(selector);
  };
  expect(() => p4.win.__truongpaper_set_paused(true)).not.toThrow();
  expect(p4.playing.paused).toBe(true);
  expect(p4.idle.paused).toBe(true);
  expect(remaining.paused).toBe(true); // CONTINUED past the throwing queried element
  expect(p4.animation.playState).toBe('paused'); // sweep still reached pauseAnimations
  p4.document.querySelectorAll = realQuery4;
  p4.win.__truongpaper_set_paused(false);
  expect(remaining.paused).toBe(false); // replayed: its deferred intent was recorded in the query leg
  expect(p4.playing.paused).toBe(false);
  // Leg 5 (round-35) — DETACHED-parked getAnimations THROW: two was-playing
  // elements parked in order; the FIRST parked element's getAnimations()
  // throws during collectAnimations, the SECOND parked element's
  // animation must still be collected (and frozen).
  const p5 = page();
  const firstParked = new p5.Media();
  firstParked.tagName = 'VIDEO';
  await firstParked.play();
  expect(firstParked.paused).toBe(false);
  firstParked.getAnimations = () => { throw new Error('parked getAnimations unavailable'); };
  firstParked.isConnected = false;
  p5.mutationObservers[0].cb([{ target: p5.root, removedNodes: [firstParked], addedNodes: [] }] as never);
  const secondParked = new p5.Media();
  secondParked.tagName = 'VIDEO';
  await secondParked.play();
  expect(secondParked.paused).toBe(false);
  const parkedAnim = {
    id: 'parked-throw-leg',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  secondParked.animations.push(parkedAnim);
  secondParked.isConnected = false;
  p5.mutationObservers[0].cb([{ target: p5.root, removedNodes: [secondParked], addedNodes: [] }] as never);
  expect(() => p5.win.__truongpaper_set_paused(true)).not.toThrow();
  expect(parkedAnim.playState).toBe('paused'); // CONTINUED into the later parked element
  expect(secondParked.paused).toBe(true); // detached pause leg reached it too
  expect(firstParked.paused).toBe(true);
  // Leg 6 (round-35) — DETACHED-parked querySelectorAll('*') THROW twin:
  // the first parked element's subtree query throws during
  // collectAnimations; the later parked element's animation (and its own
  // first-parked control animation, collected before the throw) freeze.
  const p6 = page();
  const firstQ = new p6.Media();
  firstQ.tagName = 'VIDEO';
  await firstQ.play();
  expect(firstQ.paused).toBe(false);
  const firstQAnim = {
    id: 'parked-qsa-first',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  firstQ.animations.push(firstQAnim);
  const realQsa = firstQ.querySelectorAll.bind(firstQ);
  firstQ.querySelectorAll = (selector?: string) => {
    if (selector === '*') throw new Error('parked querySelectorAll unavailable');
    return realQsa(selector);
  };
  firstQ.isConnected = false;
  p6.mutationObservers[0].cb([{ target: p6.root, removedNodes: [firstQ], addedNodes: [] }] as never);
  const secondQ = new p6.Media();
  secondQ.tagName = 'VIDEO';
  await secondQ.play();
  expect(secondQ.paused).toBe(false);
  const secondQAnim = {
    id: 'parked-qsa-second',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  secondQ.animations.push(secondQAnim);
  secondQ.isConnected = false;
  p6.mutationObservers[0].cb([{ target: p6.root, removedNodes: [secondQ], addedNodes: [] }] as never);
  expect(() => p6.win.__truongpaper_set_paused(true)).not.toThrow();
  expect(firstQAnim.playState).toBe('paused'); // control: collected via its getAnimations before the throw
  expect(secondQAnim.playState).toBe('paused'); // CONTINUED into the later parked element
  expect(secondQ.paused).toBe(true);
});

it('round-37 #22: set_volume + rate-change querySelectorAll THROW legs — guarded sweeps continue (active media, master nodes, subframes, animations, style)', async () => {
  const p = page();
  const { win, playing, idle, animation, reveal, AudioNode } = p;
  // Master-node fixture (gain leg after the media sweeps).
  const master = { gain: { value: 1 } };
  const context = {
    destination: {},
    state: 'running',
    createGain: () => master,
    addEventListener: vi.fn(),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  new AudioNode(context).connect(context.destination);
  // Subframe fixture (propagation leg after the media sweeps).
  const frame = p.makeIframe();
  p.documentIframes.push(frame);
  await playing.play(); // tracked (activeMedia) control
  idle.paused = false; // untracked autoplay: reached ONLY via the document query
  const realQuery = p.document.querySelectorAll;
  p.document.querySelectorAll = (selector?: string) => {
    if (selector === 'video, audio') throw new Error('document media query unavailable');
    return realQuery(selector);
  };
  // Leg 1 — set_volume: the throwing query must not abort the handler.
  expect(() => win.__truongpaper_set_volume(0.5)).not.toThrow();
  expect(playing.outputLevel()).toBeCloseTo(0.5); // activeMedia sweep (pre-query) landed
  expect(idle.outputLevel()).toBe(1); // query-only element honestly unreached while the query throws
  expect(master.gain.value).toBe(0.5); // CONTINUED: master-node sync after the query
  expect(frame.state?.volume).toBe(0.5); // CONTINUED: subframe propagation after the query
  // Leg 2 — rate change: same guarded sweep in the adjustments handler.
  expect(() => win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2, zoom: 2 })).not.toThrow();
  expect(playing.playbackRate).toBe(2); // activeMedia rate sweep continued past the query
  expect(idle.playbackRate).toBe(1); // query-only element honestly unreached
  expect(animation.playbackRate).toBe(2); // CONTINUED: animation rate sweep
  expect(reveal.playbackRate).toBe(1); // reveal exemption intact
  expect(String((p.root as unknown as { style: { transform: string } }).style.transform)).toContain('scale(2)'); // CONTINUED: style legs
  p.document.querySelectorAll = realQuery;
  // Healthy again: the query-only element syncs on the next sweep.
  win.__truongpaper_set_volume(0.25);
  expect(idle.outputLevel()).toBeCloseTo(0.25);
});

it('round-37 #25: throwing animation.id getter between good animations — pause + rate sweeps continue past it', () => {
  const p = page();
  const { win, animation, reveal } = p;
  const otherAnim = {
    id: 'id-throw-other-37',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  const badAnim: { playState: string; playbackRate: number; pause(): void; play(): void } = {
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  Object.defineProperty(badAnim, 'id', {
    configurable: true,
    get: () => { throw new Error('animation id getter exploded'); },
  });
  // Order: [animation, BAD, reveal, otherAnim] — bad sits BETWEEN goods.
  const live = p.document.getAnimations() as unknown[];
  live.splice(1, 0, badAnim);
  live.push(otherAnim);
  // Pause sweep: the id read must not abort the loop (or escape set_paused).
  expect(() => win.__truongpaper_set_paused(true)).not.toThrow();
  expect(animation.playState).toBe('paused'); // before the bad entry
  expect(badAnim.playState).toBe('paused'); // treated as not-reveal, handled normally
  expect(reveal.playState).toBe('running'); // reveal exemption intact
  expect(otherAnim.playState).toBe('paused'); // CONTINUED past the bad entry
  win.__truongpaper_set_paused(false);
  expect(animation.playState).toBe('running');
  // Round-38 #24: the throwing-id animation's OWN replay after thaw —
  // its id read must be guarded at REPLAY too, not merely at pause/rate
  // (a thaw-loop id read that threw would drop/skip its own play()).
  expect(badAnim.playState).toBe('running');
  expect(otherAnim.playState).toBe('running'); // thaw replayed past the bad entry too
  // Rate sweep: same continuation under a rate change.
  expect(() => win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 })).not.toThrow();
  expect(animation.playbackRate).toBe(2);
  expect(badAnim.playbackRate).toBe(2); // synced normally (id read guarded)
  expect(otherAnim.playbackRate).toBe(2); // CONTINUED past the bad entry
  expect(reveal.playbackRate).toBe(1);
});

it('round-37 #26a: throwing context.state BETWEEN good contexts — pause + thaw sweeps continue past it', async () => {
  const p = page();
  const { win, AudioNode, playing, animation } = p;
  const makeContext = (suspendImpl?: () => Promise<void>) => {
    const ctx = {
      destination: {},
      state: 'running' as string,
      createGain: vi.fn(() => ({ gain: { value: 1 } })),
      addEventListener: vi.fn(),
      suspend: vi.fn(suspendImpl ?? (async () => { ctx.state = 'suspended'; })),
      resume: vi.fn(async () => { ctx.state = 'running'; }),
    };
    new AudioNode(ctx).connect(ctx.destination); // track + master
    return ctx;
  };
  win.__truongpaper_set_volume(0.5);
  await playing.play();
  // Leg 1 — state GETTER throws (between good1 and good2). All connects
  // happen FIRST (track-time also reads sibling states); the throwing
  // getter is installed only once every context is tracked, so the pause
  // sweep is the first throwing read.
  const good1 = makeContext();
  const badState = makeContext();
  const good2 = makeContext();
  Object.defineProperty(badState, 'state', {
    configurable: true,
    get: () => { throw new Error('context state getter exploded'); },
  });
  expect(() => win.__truongpaper_set_paused(true)).not.toThrow();
  expect(good1.suspend).toHaveBeenCalledTimes(1);
  expect(good2.suspend).toHaveBeenCalledTimes(1); // CONTINUED past the throwing-state context
  // Round-50 #93 (stale-assert fix): unknown state reads as RUNNING in
  // the pause sweep (round-49 guarded read), so the bad context IS
  // suspend-called exactly once — the old "never suspended" pin
  // canonized the collector-skip bug. (Prod-owned if this fails.)
  expect(badState.suspend).toHaveBeenCalledTimes(1);
  expect(playing.paused).toBe(true); // media sweep after the contexts still ran
  expect(animation.playState).toBe('paused'); // animation sweep still ran
  // Heal the getter, then thaw: the goods resume, and the bad context
  // resumes exactly once too — it IS in the host-suspended set (the
  // suspend-called assert above), and the thaw resumes its set members
  // without re-reading their pre-suspend state. (Round-50 #93: the old
  // resume-0 pin matched the stale never-suspended assumption.)
  Object.defineProperty(badState, 'state', { configurable: true, writable: true, value: 'running' });
  win.__truongpaper_set_paused(false);
  expect(good1.resume).toHaveBeenCalledTimes(1);
  expect(good2.resume).toHaveBeenCalledTimes(1);
  expect(badState.resume).toHaveBeenCalledTimes(1);
});

it('round-38 #21 (round-51 semantics): throwing state poisoned AFTER pause (during suspended) — THAW collectors treat unknown state as not-closed (included in resume + master syncs)', async () => {
  const p = page();
  const { win, AudioNode, playing, animation } = p;
  // Plain contexts (own suspend/resume, Captured masters) tracked via
  // AudioNode.connect like the #26a leg — but here every context
  // SUSPENDS NORMALLY first; the poison lands only once the bad context
  // is INSIDE the suspended set, so the thaw-time collectors are the
  // ones that must guard it (the #26a leg poisoned before pause, so its
  // bad context never entered the suspended set and thaw never saw it).
  const makeContext = () => {
    const ctx: {
      destination: object; state: string; master: { gain: { value: number } };
      createGain: ReturnType<typeof vi.fn>; addEventListener: ReturnType<typeof vi.fn>;
      suspend: ReturnType<typeof vi.fn>; resume: ReturnType<typeof vi.fn>;
    } = {
      destination: {},
      state: 'running',
      master: { gain: { value: 1 } },
      createGain: vi.fn(() => ctx.master),
      addEventListener: vi.fn(),
      suspend: vi.fn(async () => { ctx.state = 'suspended'; }),
      resume: vi.fn(async () => { ctx.state = 'running'; }),
    };
    new AudioNode(ctx).connect(ctx.destination); // track + master
    return ctx;
  };
  win.__truongpaper_set_volume(0.5);
  await playing.play();
  const good1 = makeContext();
  const bad = makeContext();
  const good2 = makeContext();
  // Pause NORMALLY: all three suspend and enter the suspended set.
  win.__truongpaper_set_paused(true);
  expect(good1.suspend).toHaveBeenCalledTimes(1);
  expect(bad.suspend).toHaveBeenCalledTimes(1);
  expect(good2.suspend).toHaveBeenCalledTimes(1);
  expect(playing.paused).toBe(true);
  expect(animation.playState).toBe('paused');
  // Poison bad's state getter NOW (mid-suspension, bad already tracked
  // in masterContexts/suspendedContexts/allContexts).
  Object.defineProperty(bad, 'state', {
    configurable: true,
    get: () => { throw new Error('context state getter exploded at thaw'); },
  });
  // addSuspendedContext SIBLING guard: a late context connecting while
  // paused adds itself via addSuspendedContext, which scans the existing
  // suspended refs — the poisoned sibling must be skipped per-ref, the
  // add must still land (late suspends), and the connect must not throw.
  const late = makeContext();
  // NOTE: makeContext's connect above already ran the connect-while-paused
  // path for `late` (track + master + suspended-add + host suspend).
  expect(late.suspend).toHaveBeenCalledTimes(1);
  // liveMasterContexts guard: a mid-pause volume sync collects live
  // masters through the poisoned sibling without throwing. (Gain VALUES
  // are asserted after the thaw below: while paused every master gain
  // sits at 0, so skip-vs-sync is only observable once the thaw's
  // syncMasterNodes restores live masters to masterVolume.)
  expect(() => win.__truongpaper_set_volume(0.75)).not.toThrow();
  // THAW with the poison live: round-51 collectors treat a throwing
  // state read as unknown/not-closed (liveAllContexts parity), so bad
  // is INCLUDED — resumed exactly once and its master restored — while
  // the thaw still must not throw and the replay after runs.
  expect(() => win.__truongpaper_set_paused(false)).not.toThrow();
  expect(good1.resume).toHaveBeenCalledTimes(1);
  expect(good2.resume).toHaveBeenCalledTimes(1);
  expect(late.resume).toHaveBeenCalledTimes(1);
  expect(bad.resume).toHaveBeenCalledTimes(1); // unknown state reads as not-closed: resumed
  expect(playing.paused).toBe(false); // media replay CONTINUED past the poisoned context
  expect(animation.playState).toBe('running'); // animation replay CONTINUED
  // liveMasterContexts at the thaw sync: live masters (including the
  // unknown-state sibling) restore to the (mid-pause-set) volume.
  expect(good1.master.gain.value).toBe(0.75);
  expect(good2.master.gain.value).toBe(0.75);
  expect(late.master.gain.value).toBe(0.75);
  expect(bad.master.gain.value).toBe(0.75);
  // Heal + re-run: bad was KEPT tracked through every throwing sweep
  // (per-ref continue, never pruned-as-closed), so a fresh pause with a
  // readable running state suspends it again.
  Object.defineProperty(bad, 'state', { configurable: true, writable: true, value: 'running' });
  // Round-39 #25: masterContexts RETENTION + post-heal volume resync —
  // bad's master gain is still the paused 0 from the skipped thaw sync.
  // A post-heal volume sync must reach it (liveMasterContexts still
  // carries it because no throwing sweep pruned it): a per-ref-guard
  // mutant that DROPPED the poisoned context from masterContexts would
  // leave its gain at 0 here while the goods resync to 0.6.
  win.__truongpaper_set_volume(0.6);
  expect(bad.master.gain.value).toBe(0.6);
  expect(good1.master.gain.value).toBe(0.6);
  expect(good2.master.gain.value).toBe(0.6);
  expect(late.master.gain.value).toBe(0.6);
  win.__truongpaper_set_paused(true);
  expect(bad.suspend).toHaveBeenCalledTimes(2);
  win.__truongpaper_set_paused(false);
  expect(bad.resume).toHaveBeenCalledTimes(2); // thaw-while-poisoned + healed thaw
});

it('round-37 #26b: SYNCHRONOUSLY throwing suspend between good contexts — pause + thaw continue past it', async () => {
  const p = page();
  const { win, AudioNode, playing, animation } = p;
  const makeContext = (suspendImpl?: () => Promise<void>) => {
    const ctx = {
      destination: {},
      state: 'running' as string,
      createGain: vi.fn(() => ({ gain: { value: 1 } })),
      addEventListener: vi.fn(),
      suspend: vi.fn(suspendImpl ?? (async () => { ctx.state = 'suspended'; })),
      resume: vi.fn(async () => { ctx.state = 'running'; }),
    };
    new AudioNode(ctx).connect(ctx.destination);
    return ctx;
  };
  win.__truongpaper_set_volume(0.5);
  await playing.play();
  const good3 = makeContext();
  const badSuspend = makeContext(() => { throw new Error('suspend exploded synchronously'); });
  const good4 = makeContext();
  expect(() => win.__truongpaper_set_paused(true)).not.toThrow();
  expect(good3.suspend).toHaveBeenCalledTimes(1);
  expect(badSuspend.suspend).toHaveBeenCalledTimes(1); // attempted, threw sync — isolated
  expect(good4.suspend).toHaveBeenCalledTimes(1); // CONTINUED past the sync throw
  expect(animation.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  expect(good3.resume).toHaveBeenCalledTimes(1);
  expect(good4.resume).toHaveBeenCalledTimes(1); // thaw continued past the bad context
  expect(animation.playState).toBe('running');
});

it('round-36 #25a: tracked pauseMedia THROW in activeMedia loop — throwing paused getter does not abort the sweep', async () => {
  const makeThrowingPaused = (p: ReturnType<typeof page>) => {
    const el = new p.Media();
    el.tagName = 'VIDEO';
    return el;
  };
  const breakPausedGetter = (el: InstanceType<ReturnType<typeof page>['Media']>) => {
    Object.defineProperty(el, 'paused', {
      configurable: true,
      get: () => { throw new Error('tracked paused getter exploded'); },
    });
  };
  const healPausedGetter = (el: InstanceType<ReturnType<typeof page>['Media']>, value: boolean) => {
    Object.defineProperty(el, 'paused', { configurable: true, writable: true, value });
  };
  // Leg A — activeMedia loop: the throwing element is TRACKED FIRST
  // (play order = activeMedia order), reached via pauseMedia in the
  // unguarded active loop ahead of the document query. Remaining
  // tracked media + the animation sweep must still run.
  {
    const p = page();
    const throwing = makeThrowingPaused(p);
    await throwing.play();
    expect(throwing.paused).toBe(false);
    await p.playing.play();
    await p.idle.play();
    breakPausedGetter(throwing);
    expect(() => p.win.__truongpaper_set_paused(true)).not.toThrow();
    expect(p.playing.paused).toBe(true); // CONTINUED past the throwing tracked element
    expect(p.idle.paused).toBe(true);
    expect(p.animation.playState).toBe('paused'); // sweep still reached pauseAnimations
    healPausedGetter(throwing, true);
    p.win.__truongpaper_set_paused(false);
    expect(p.playing.paused).toBe(false); // replayed normally
    expect(p.idle.paused).toBe(false);
    expect(p.animation.playState).toBe('running');
  }
});

it('round-36 #25b: tracked pauseMedia THROW in detached-playing loop — throwing paused getter does not abort the sweep', async () => {
  const makeThrowingPaused = (p: ReturnType<typeof page>) => {
    const el = new p.Media();
    el.tagName = 'VIDEO';
    return el;
  };
  const breakPausedGetter = (el: InstanceType<ReturnType<typeof page>['Media']>) => {
    Object.defineProperty(el, 'paused', {
      configurable: true,
      get: () => { throw new Error('tracked paused getter exploded'); },
    });
  };
  const healPausedGetter = (el: InstanceType<ReturnType<typeof page>['Media']>, value: boolean) => {
    Object.defineProperty(el, 'paused', { configurable: true, writable: true, value });
  };
  // Leg B — detached-playing loop: two was-playing parks in order; the
  // FIRST parked element's paused getter throws in pauseMedia during
  // the detached loop — the later parked element (and pauseAnimations)
  // must still be reached.
  {
    const p = page();
    const firstParked = makeThrowingPaused(p);
    await firstParked.play();
    expect(firstParked.paused).toBe(false);
    firstParked.isConnected = false;
    p.mutationObservers[0].cb([{ target: p.root, removedNodes: [firstParked], addedNodes: [] }] as never);
    const secondParked = new p.Media();
    secondParked.tagName = 'VIDEO';
    await secondParked.play();
    expect(secondParked.paused).toBe(false);
    const parkedAnim = {
      id: 'tracked-throw-detached-anim',
      playState: 'running',
      playbackRate: 1,
      pause() { this.playState = 'paused'; },
      play() { this.playState = 'running'; },
    };
    secondParked.animations.push(parkedAnim);
    secondParked.isConnected = false;
    p.mutationObservers[0].cb([{ target: p.root, removedNodes: [secondParked], addedNodes: [] }] as never);
    breakPausedGetter(firstParked);
    expect(() => p.win.__truongpaper_set_paused(true)).not.toThrow();
    expect(secondParked.paused).toBe(true); // CONTINUED past the throwing detached element
    expect(parkedAnim.playState).toBe('paused'); // pauseAnimations still reached
    expect(p.animation.playState).toBe('paused');
    healPausedGetter(firstParked, true);
    p.win.__truongpaper_set_paused(false);
    expect(parkedAnim.playState).toBe('running');
  }
});

// ---------------------------------------------------------------------
// Round-40 legs (native-timer throws #26, page-suspend poison #29,
// throwing paused/ended/onPlay #30, ctor/connect throwing-state #31,
// timing-trap throwing playState #32). The round-39 production guards
// for these sites previously had no legs.
// ---------------------------------------------------------------------

it('round-40 #26: native timer ARM throws at schedule — setTimeout swallows it, entry stays pending, thaw retry arms and fires', () => {
  const p = page();
  const { win, clock, timeout } = p;
  clock.t = 0;
  timeout.mockImplementationOnce(() => { throw new Error('native setTimeout exploded'); });
  const tick = vi.fn();
  let id = 0;
  expect(() => { id = win.setTimeout(tick, 1000); }).not.toThrow();
  expect(id).toBeGreaterThan(0); // page-facing id still issued
  expect(p.timerHandles.size).toBe(0); // nothing armed natively (arm threw, guarded)
  expect(tick).not.toHaveBeenCalled();
  // Freeze (handle null: skipped) + thaw retries the arm — now healthy.
  win.__truongpaper_set_paused(true);
  win.__truongpaper_set_paused(false);
  const thawed = p.latestTimer()!;
  expect(thawed).toBeTruthy();
  expect(thawed[1].delay).toBe(1000);
  p.fireTimerHandle(thawed[0]);
  expect(tick).toHaveBeenCalledTimes(1);
});

it('round-40 #26: native timer CANCEL throws at freeze — pause continues past it, later timers still frozen, thaw re-arms all', () => {
  const p = page();
  const { win, clock, clearTimeoutNative } = p;
  clock.t = 0;
  const tickA = vi.fn();
  const tickB = vi.fn();
  win.setTimeout(tickA, 1000);
  const handleA = p.latestTimer()![0];
  win.setTimeout(tickB, 2000);
  const handleB = p.latestTimer()![0];
  expect(p.timerHandles.size).toBe(2);
  // Every native cancel throws during the freeze sweep.
  clearTimeoutNative.mockImplementation(() => { throw new Error('native clearTimeout exploded'); });
  expect(() => win.__truongpaper_set_paused(true)).not.toThrow();
  // BOTH cancels were attempted (the loop continued past the first throw).
  const attempted = clearTimeoutNative.mock.calls.map(([h]) => h);
  expect(attempted).toContain(handleA);
  expect(attempted).toContain(handleB);
  // Handles were nulled despite the throws (orphans remain in the fake map).
  clearTimeoutNative.mockImplementation((h: number) => { p.timerHandles.delete(h); });
  win.__truongpaper_set_paused(false);
  const fresh = [...p.timerHandles.entries()].filter(([h]) => h !== handleA && h !== handleB);
  expect(fresh).toHaveLength(2); // thaw re-armed BOTH entries cleanly
  for (const [h] of fresh) p.fireTimerHandle(h);
  expect(tickA).toHaveBeenCalledTimes(1);
  expect(tickB).toHaveBeenCalledTimes(1);
});

it('round-40 #26: native timer ARM throws at THAW for one entry — remaining entries still thaw-arm, the skipped entry retries next thaw', () => {
  const p = page();
  const { win, clock, timeout } = p;
  clock.t = 0;
  const tickA = vi.fn();
  const tickB = vi.fn();
  win.setTimeout(tickA, 1000);
  win.setTimeout(tickB, 2000);
  win.__truongpaper_set_paused(true);
  expect(p.timerHandles.size).toBe(0); // frozen clean
  timeout.mockImplementationOnce(() => { throw new Error('native setTimeout exploded at thaw'); });
  expect(() => win.__truongpaper_set_paused(false)).not.toThrow();
  // Only B thaw-armed (A's arm threw once, guarded per-entry).
  expect(p.timerHandles.size).toBe(1);
  const thawedB = p.latestTimer()!;
  expect(thawedB[1].delay).toBe(2000);
  p.fireTimerHandle(thawedB[0]);
  expect(tickB).toHaveBeenCalledTimes(1);
  expect(tickA).not.toHaveBeenCalled();
  // Next freeze/thaw retries A (the Once-throw is consumed).
  win.__truongpaper_set_paused(true);
  win.__truongpaper_set_paused(false);
  const retriedA = [...p.timerHandles.entries()].find(([, e]) => e.delay === 1000)!;
  expect(retriedA).toBeTruthy();
  p.fireTimerHandle(retriedA[0]);
  expect(tickA).toHaveBeenCalledTimes(1);
});

it('round-40 #26: native timer CANCEL throws at RATE change — re-arms continue at the new rate and the style legs still run', () => {
  const p = page();
  const { win, clock, clearTimeoutNative } = p;
  clock.t = 0;
  const tickA = vi.fn();
  const tickB = vi.fn();
  win.setTimeout(tickA, 1000);
  const handleA = p.latestTimer()![0];
  win.setTimeout(tickB, 1000);
  const handleB = p.latestTimer()![0];
  clearTimeoutNative.mockImplementation(() => { throw new Error('native clearTimeout exploded at rate'); });
  expect(() => win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2, brightness: 2 })).not.toThrow();
  const attempted = clearTimeoutNative.mock.calls.map(([h]) => h);
  expect(attempted).toContain(handleA);
  expect(attempted).toContain(handleB); // loop continued past the first throw
  clearTimeoutNative.mockImplementation((h: number) => { p.timerHandles.delete(h); });
  // Both entries re-armed at the NEW rate: fresh 500ms handles (orphan
  // 1000ms handles remain because their cancels threw).
  const rearmed = [...p.timerHandles.entries()].filter(([, e]) => e.delay === 500);
  expect(rearmed).toHaveLength(2);
  for (const [h] of rearmed) p.fireTimerHandle(h);
  expect(tickA).toHaveBeenCalledTimes(1);
  expect(tickB).toHaveBeenCalledTimes(1);
  // The style legs AFTER the timer loop still ran (loop not aborted).
  // (Production maps adj.brightness 2 → CSS brightness(1+2)=3.)
  expect(p.root.style.filter).toContain('brightness(3)');
});

it('round-40 #26: native CANCEL throws in fireTimer\'s interval re-arm — the re-arm still lands (no escape from the native callback)', () => {
  const p = page();
  const { win, clock, clearTimeoutNative } = p;
  clock.t = 0;
  const tick = vi.fn();
  let midHandlerHandle: number | undefined;
  win.setInterval(() => {
    tick();
    win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
    midHandlerHandle = [...p.timerHandles.entries()].filter(([, e]) => e.delay === 550).at(-1)?.[0];
  }, 1000);
  const armed = p.latestTimer()!;
  clock.t = 900;
  clearTimeoutNative.mockImplementation(() => { throw new Error('native clearTimeout exploded at re-arm'); });
  expect(() => p.fireTimerHandle(armed[0])).not.toThrow();
  clearTimeoutNative.mockImplementation((h: number) => { p.timerHandles.delete(h); });
  expect(tick).toHaveBeenCalledTimes(1);
  expect(midHandlerHandle).toBeDefined();
  // The finally's cancel of the stale mid-handler handle was ATTEMPTED
  // (threw, guarded) and the interval still re-armed fresh at 550.
  expect(clearTimeoutNative.mock.calls.map(([h]) => h)).toContain(midHandlerHandle);
  const rearmed = [...p.timerHandles.entries()].filter(([, e]) => e.delay === 550 && e.cb !== undefined).at(-1)!;
  expect(rearmed[0]).not.toBe(midHandlerHandle);
  p.fireTimerHandle(rearmed[0]);
  expect(tick).toHaveBeenCalledTimes(2);
});

it('round-41 #49: adjustments with a null root AFTER install + throwing root.style legs — style legs skip safely per-property, subframe propagation still runs', async () => {
  const p = page();
  const { win } = p;
  const frame = p.makeIframe();
  p.documentIframes.push(frame);
  await p.playing.play(); // tracked control for the rate leg
  // Leg A — documentElement becomes null AFTER install (the root the
  // preload captured at install is gone): the style legs must skip
  // without throwing, the rate legs above them still run, and the
  // subframe propagation AFTER the style block still delivers.
  (p.document as { documentElement: unknown }).documentElement = null;
  expect(() => win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2, brightness: 0.5 })).not.toThrow();
  expect(p.playing.playbackRate).toBe(2); // rate leg ran (pre-style)
  expect(frame.state?.adjustments).toMatchObject({ playbackSpeed: 2, brightness: 0.5 }); // CONTINUED: propagation
  // Leg B — root restored but its `style` GETTER throws: every style
  // property leg is individually guarded, nothing escapes, and the
  // propagation below still delivers to BOTH frames.
  (p.document as { documentElement: unknown }).documentElement = p.root;
  Object.defineProperty(p.root, 'style', {
    configurable: true,
    get: () => { throw new Error('root style getter exploded41'); },
  });
  const frame2 = p.makeIframe();
  p.documentIframes.push(frame2);
  expect(() => win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3, zoom: 2 })).not.toThrow();
  expect(frame2.state?.adjustments).toMatchObject({ playbackSpeed: 3, zoom: 2 });
  expect(frame.state?.adjustments).toMatchObject({ playbackSpeed: 3, zoom: 2 });
  // Leg C — throwing style SETTER for ONE property (transform): the
  // filter leg after it still lands (per-property isolation), and
  // propagation still runs.
  Object.defineProperty(p.root, 'style', { configurable: true, writable: true, value: {} as Record<string, string> });
  const styleObj = (p.root as unknown as { style: Record<string, string> }).style;
  Object.defineProperty(styleObj, 'transform', {
    configurable: true,
    get: () => '',
    set: () => { throw new Error('transform setter exploded41'); },
  });
  expect(() => win.__truongpaper_apply_web_adjustments({ zoom: 2, brightness: 0.5 })).not.toThrow();
  expect(styleObj.filter).toContain('brightness(1.5)'); // CONTINUED past the throwing transform setter
  expect(frame2.state?.adjustments).toMatchObject({ zoom: 2, brightness: 0.5 });
});

it('round-40 #29: PAGE-suspended context poisoned (state throws) — thaw collectors + page-suspended prune skip it per-ref; replay still runs', async () => {
  const p = page();
  const { win, playing, animation } = p;
  type CtxCtor = new () => InstanceType<typeof p.FakeAudioContext>;
  const Ctx = (win as unknown as { AudioContext: CtxCtor }).AudioContext;
  const good = new Ctx();
  const bad = new Ctx();
  await playing.play();
  // Host pause: both host-suspended (native counts).
  win.__truongpaper_set_paused(true);
  expect(good.suspendCalls).toBe(1);
  expect(bad.suspendCalls).toBe(1);
  expect(playing.paused).toBe(true);
  // The PAGE suspends `bad` DURING the pause: the prototype wrap
  // records the page intent (native call still executes).
  await bad.suspend();
  expect(bad.suspendCalls).toBe(2);
  // Poison bad's state getter NOW — after BOTH the host-suspended set
  // and the page-suspended record hold it, so the thaw-time collectors
  // (liveSuspendedContexts) AND the page-suspended prune loop are the
  // readers that must guard it (the round-38 #21 leg poisoned a
  // host-only suspended context; this leg's prune loop is distinct).
  Object.defineProperty(bad, 'state', {
    configurable: true,
    get: () => { throw new Error('page-suspended state getter exploded at thaw'); },
  });
  // THAW with the poison live: must not throw, good resumes exactly
  // once, bad never resumes, and the media/animation replay AFTER the
  // prune loop still runs.
  expect(() => win.__truongpaper_set_paused(false)).not.toThrow();
  expect(good.resumeCalls).toBe(1);
  expect(good.state).toBe('running');
  expect(bad.resumeCalls).toBe(0);
  expect(playing.paused).toBe(false); // replay reached past the poisoned prune
  expect(animation.playState).toBe('running');
  // Heal: bad was KEPT in the page-suspended record through the
  // throwing prune (unknown ≠ closed), so the page's own resume now
  // works through the wrap and clears it.
  Object.defineProperty(bad, 'state', { configurable: true, writable: true, value: 'suspended' });
  await bad.resume();
  expect(bad.resumeCalls).toBe(1);
  expect(bad.state).toBe('running');
});

it('round-40 #30: media EVENT handlers survive throwing paused/ended getters — each read guarded independently (delete still lands via the readable twin; both-unknown never deletes)', async () => {
  const setupTracked = async (p: ReturnType<typeof page>) => {
    const MediaCtor = p.playing.constructor as unknown as new () => typeof p.playing;
    const extra = new MediaCtor();
    await extra.play(); // tracked (listeners ensured)
    p.win.__truongpaper_set_volume(0.5);
    expect(extra.outputLevel()).toBeCloseTo(0.5);
    return extra;
  };
  const poison = (el: InstanceType<ReturnType<typeof page>['Media']>, key: 'paused' | 'ended') => {
    Object.defineProperty(el, key, {
      configurable: true,
      get: () => { throw new Error(`${key} getter exploded`); },
    });
  };
  // Leg A — paused THROWS, ended=true: the ended read still deletes.
  {
    const p = page();
    const extra = await setupTracked(p);
    extra.ended = true;
    poison(extra, 'paused');
    expect(() => extra.dispatchEvent(new Event('ended'))).not.toThrow();
    p.win.__truongpaper_set_volume(0.25);
    expect(extra.outputLevel()).toBeCloseTo(0.5); // deleted: no resync
  }
  // Leg B — ended THROWS, paused=true: the paused read still deletes.
  {
    const p = page();
    const extra = await setupTracked(p);
    extra.paused = true;
    poison(extra, 'ended');
    expect(() => extra.dispatchEvent(new Event('pause'))).not.toThrow();
    p.win.__truongpaper_set_volume(0.25);
    expect(extra.outputLevel()).toBeCloseTo(0.5); // deleted: no resync
  }
  // Leg C — BOTH throw: unknown reads count as false for the delete —
  // the element STAYS tracked (volume sync still reaches it).
  {
    const p = page();
    const extra = await setupTracked(p);
    poison(extra, 'paused');
    poison(extra, 'ended');
    expect(() => extra.dispatchEvent(new Event('pause'))).not.toThrow();
    p.win.__truongpaper_set_volume(0.75);
    expect(extra.outputLevel()).toBeCloseTo(0.75); // still tracked
  }
  // Leg D — round-41 #44 EMPTY dispatch poisoned too: BOTH getters throw
  // on a tracked, host-paused element with a deferred play. The emptied
  // dispatch must not throw, and the emptied reset-clear leg must STILL
  // run past the poisoned reads (unknown counts as false for the
  // delete, the clear is unconditional) — thaw must NOT replay idle,
  // while the unpoisoned control replays.
  {
    const p = page();
    const { win, idle, playing } = p;
    win.__truongpaper_set_paused(true);
    await idle.play(); // suppressed → deferred intent (tracked)
    await playing.play(); // control
    expect(idle.paused).toBe(true);
    expect(playing.paused).toBe(true);
    poison(idle, 'paused');
    poison(idle, 'ended');
    expect(() => idle.dispatchEvent(new Event('emptied'))).not.toThrow();
    // Heal the getters (paused stayed true through the suppressed play).
    Object.defineProperty(idle, 'paused', { configurable: true, writable: true, value: true });
    Object.defineProperty(idle, 'ended', { configurable: true, writable: true, value: false });
    win.__truongpaper_set_paused(false);
    expect(idle.paused).toBe(true); // NOT replayed: emptied clear landed past the poison
    expect(playing.paused).toBe(false); // control replayed
  }
});

it('round-40 #30: onPlay with a throwing paused getter — listener never throws out of the play dispatch, rate sync still lands before the guarded pauseMedia', async () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_set_paused(true);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  const fresh = new p.Media();
  expect(fresh.playbackRate).toBe(1);
  fresh.paused = false; // the browser starting it natively (autoplay)
  // pauseMedia (called by onPlay while host-paused) reads `paused`
  // unguarded — onPlay's round-39 guard must contain the throw.
  Object.defineProperty(fresh, 'paused', {
    configurable: true,
    get: () => { throw new Error('onPlay paused getter exploded'); },
  });
  expect(() => p.fire('play', fresh)).not.toThrow();
  expect(fresh.playbackRate).toBe(2); // syncRate ran BEFORE the guarded pause leg
  // pauseMedia threw at its read (contained), so the native pause
  // never ran: heal the getter and confirm it is still playing.
  Object.defineProperty(fresh, 'paused', { configurable: true, writable: true, value: false });
  expect(fresh.paused).toBe(false);
  win.__truongpaper_set_paused(false); // thaw unaffected
});

it('round-40 #31: AudioContext CTOR wrap with a throwing `state` accessor — construction survives while paused, host suspend still attempted; readable-accessor twin suspends normally', async () => {
  type AccCtx = InstanceType<ReturnType<typeof page>['FakeAudioContext']> & { __stateGets: number; __stateLevel: string };
  // Readable-accessor control: `state` as a get/set pair from
  // construction (harness variant — live before the ctor wrap's
  // post-construction read). The wrap suspends it mid-pause exactly
  // like a field-shaped context, through the accessor pair.
  const pRead = page(true, { audioContextStateAccessor: 'readable' });
  const ReadCtor = (pRead.win as unknown as { AudioContext: new () => AccCtx }).AudioContext;
  pRead.win.__truongpaper_set_paused(true);
  const readable = new ReadCtor();
  expect(readable.__stateGets).toBeGreaterThan(0); // wrap read through the accessor
  expect(readable.suspendCalls).toBe(1);
  expect(readable.__stateLevel).toBe('suspended'); // getter+setter pair carried the suspend
  expect(readable.state).toBe('suspended');
  pRead.win.__truongpaper_set_paused(false);
  expect(readable.resumeCalls).toBe(1);
  expect(readable.__stateLevel).toBe('running');
  // Throwing getter from the first read: construction must NOT throw
  // out of the ctor wrap (the native construction already succeeded),
  // and unknown state is treated as running for the host suspend.
  const pThrow = page(true, { audioContextStateAccessor: 'throwing' });
  const ThrowCtor = (pThrow.win as unknown as { AudioContext: new () => AccCtx }).AudioContext;
  pThrow.win.__truongpaper_set_paused(true);
  let throwing!: AccCtx;
  expect(() => { throwing = new ThrowCtor(); }).not.toThrow();
  expect(throwing.__stateGets).toBeGreaterThan(0); // the wrap really read through the throwing getter
  expect(throwing.suspendCalls).toBe(1); // host suspend attempted despite unknown state (treated running)
  expect(throwing.__stateLevel).toBe('suspended'); // the suspend write landed via the setter
  // Heal + thaw: kept in the host-suspended set, resume attempted once.
  Object.defineProperty(throwing, 'state', { configurable: true, writable: true, value: 'suspended' });
  pThrow.win.__truongpaper_set_paused(false);
  expect(throwing.resumeCalls).toBe(1);
  expect(throwing.state).toBe('running');
});

it('round-40 #31: AudioNode CONNECT wrap with a throwing `state` accessor — connect survives while paused (host suspend attempted), and while running no suspend is attempted', async () => {
  const p = page();
  const { win, AudioNode } = p;
  const makeThrowingContext = () => {
    let level = 'running';
    const ctx = {
      destination: {},
      createGain: vi.fn(() => ({ gain: { value: 1 } })),
      addEventListener: vi.fn(),
      suspend: vi.fn(async () => { level = 'suspended'; }),
      resume: vi.fn(async () => { level = 'running'; }),
    };
    Object.defineProperty(ctx, 'state', {
      configurable: true,
      get: () => { throw new Error('connect state getter exploded'); },
      set: (v: string) => { level = v; },
    });
    const heal = (value: string) => {
      Object.defineProperty(ctx, 'state', { configurable: true, writable: true, value });
    };
    return { ctx, heal, level: () => level };
  };
  // Running-phase connect: the state read is skipped entirely (paused
  // gate), so a throwing getter cannot reach it and no suspend fires.
  const runningLeg = makeThrowingContext();
  expect(() => new AudioNode(runningLeg.ctx).connect(runningLeg.ctx.destination)).not.toThrow();
  expect(runningLeg.ctx.suspend).not.toHaveBeenCalled();
  // Paused-phase connect: the guarded read treats unknown as running
  // and the host suspend is still attempted (a mid-pause-sounding
  // context must not escape by having an unreadable state).
  win.__truongpaper_set_paused(true);
  const pausedLeg = makeThrowingContext();
  expect(() => new AudioNode(pausedLeg.ctx).connect(pausedLeg.ctx.destination)).not.toThrow();
  expect(pausedLeg.ctx.suspend).toHaveBeenCalledTimes(1);
  expect(pausedLeg.level()).toBe('suspended');
  // Heal + thaw: it joined the host-suspended set at connect, so the
  // thaw resumes it exactly once.
  pausedLeg.heal('suspended');
  win.__truongpaper_set_paused(false);
  expect(pausedLeg.ctx.resume).toHaveBeenCalledTimes(1);
});

it('round-40 #32: timing trap with a throwing playState accessor — the seek assignment does not throw and the re-pause still lands (unknown treated as running)', () => {
  const p = page();
  const { win } = p;
  type AnimCtor = typeof p.FakeAnimation;
  const element = new p.FakeElement();
  const anim = element.animate(undefined, { id: 'timing-throw-40' }) as InstanceType<AnimCtor>;
  // Idle at pause time so the sweep installs the seek traps
  // (wrapAnimationPause else-branch), then a control seek proves the
  // trap is live before the poison: seek-restart → re-paused.
  anim.playState = 'idle';
  win.__truongpaper_set_paused(true);
  anim.currentTime = 5;
  expect(anim.playState).toBe('paused'); // trap live (precondition)
  // Re-idle + poison playState as a get/set pair (getter throws, setter
  // stores — the native seek's own playState write must still land).
  let level = 'idle';
  Object.defineProperty(anim, 'playState', {
    configurable: true,
    get: () => { throw new Error('playState getter exploded'); },
    set: (v: string) => { level = v; },
  });
  // The trap setter: native seek lands, syncAnimationRate runs, the
  // throwing playState read is guarded to 'running' → host re-pause.
  expect(() => { anim.currentTime = 9; }).not.toThrow();
  expect(anim.currentTime).toBe(9); // the seek itself landed natively
  // Heal the getter: the re-pause landed despite the unreadable state.
  Object.defineProperty(anim, 'playState', { configurable: true, writable: true, value: level });
  expect(anim.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  expect(anim.playState).toBe('running'); // thaw replays it
});

// ---------------------------------------------------------------------------
// Round-42 slice 93: nativeRequest throw-for-real-callback fallback,
// clock-poison (throw/NaN) pause + adjustments legs, media listener
// mid-loop throw, and shadow-root listener throws via the attachShadow
// wrap + scan.

it('round-42 #93: native rIC throws AND nativeRequest throws for the REAL callback → scheduleIdleViaFrame arms the 50ms timeout fallback and still delivers', () => {
  const p = page(true, { withIdleCallback: true });
  const { win } = p;
  const ric = (win as unknown as Record<string, unknown>).requestIdleCallback as (cb: (d: { didTimeout: boolean }) => void, o?: unknown) => number;
  const cic = (win as unknown as Record<string, unknown>).cancelIdleCallback as (id: number) => void;
  // Native idle requests, then throws (exotic engine); the frame fallback
  // also throws for this REAL function callback (harness vi.fn leg).
  p.nativeIdleRequest.mockImplementationOnce(() => { throw new Error('native rIC unavailable (round-42)'); });
  p.nativeRequest.mockImplementationOnce(() => { throw new Error('native rAF unavailable (round-42)'); });
  const deadlines: Array<{ didTimeout: boolean }> = [];
  const cb = vi.fn((d: unknown) => { deadlines.push(d as { didTimeout: boolean }); });
  let id!: number;
  expect(() => { id = ric(cb); }).not.toThrow();
  expect(typeof id).toBe('number');
  expect(p.pendingFrames.size).toBe(0); // frame leg refused
  // The frame-failed fallback arms the 50ms synthetic-budget timer.
  const [, timerEntry] = p.latestTimer()!;
  expect(timerEntry.delay).toBe(50);
  p.fireTimerHandle(p.latestTimer()![0]);
  expect(cb).toHaveBeenCalledTimes(1);
  expect(deadlines[0].didTimeout).toBe(true);
  // Cancel leg: both legs throw again; cancelling the queued entry
  // reaches the armed timer (generation-stale) and nothing delivers.
  p.nativeIdleRequest.mockImplementationOnce(() => { throw new Error('native rIC unavailable (round-42)'); });
  p.nativeRequest.mockImplementationOnce(() => { throw new Error('native rAF unavailable (round-42)'); });
  const cb2 = vi.fn();
  const id2 = ric(cb2);
  const [handle2] = p.latestTimer()!;
  cic(id2);
  p.fireTimerHandle(handle2);
  expect(cb2).not.toHaveBeenCalled();
  // No-native-pair twin: scheduleIdleViaFrame directly; a throwing
  // nativeRequest for the real callback arms the same 50ms fallback.
  const p2 = page();
  const ric2 = (p2.win as unknown as Record<string, unknown>).requestIdleCallback as (cb: (d: { didTimeout: boolean }) => void, o?: unknown) => number;
  p2.nativeRequest.mockImplementationOnce(() => { throw new Error('native rAF unavailable (round-42 no-native)'); });
  const cb3 = vi.fn();
  expect(() => { ric2(cb3); }).not.toThrow();
  expect(p2.pendingFrames.size).toBe(0);
  expect(p2.latestTimer()![1].delay).toBe(50);
  p2.fireTimerHandle(p2.latestTimer()![0]);
  expect(cb3).toHaveBeenCalledTimes(1);
});

it('round-42 #93: clock poison at set_paused — perf throw / date throw / NaN reads never latch a half-toggle (sweep + replay still run)', () => {
  const poison = (p: ReturnType<typeof page>, kind: string) => {
    if (kind === 'perf-throw') p.clock.fault = 'throw';
    else if (kind === 'date-throw') p.wall.fault = 'throw';
    else if (kind === 'perf-nan') p.clock.t = Number.NaN;
    else if (kind === 'date-nan') p.wall.t = Number.NaN;
  };
  const heal = (p: ReturnType<typeof page>, start: number) => {
    p.clock.fault = ''; p.wall.fault = '';
    p.clock.t = 1600; p.wall.t = start + 1600;
  };
  for (const kind of ['perf-throw', 'date-throw', 'perf-nan', 'date-nan']) {
    const p = page();
    const { win, clock, wall } = p;
    const start = wall.t;
    clock.t = 100; wall.t = start + 100;
    win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 }); // healthy bases
    clock.t = 600; wall.t = start + 600;
    expect(p.animation.playState).toBe('running'); // precondition: running
    poison(p, kind);
    // The toggle must COMPLETE (not throw after the flip): the pause
    // sweep reaches the animations exactly like a healthy pause.
    expect(() => win.__truongpaper_set_paused(true), kind).not.toThrow();
    expect(p.animation.playState, kind).toBe('paused');
    heal(p, start);
    // And the thaw is not latched behind a half-toggle: it replays.
    expect(() => win.__truongpaper_set_paused(false), kind).not.toThrow();
    expect(p.animation.playState, kind).toBe('running');
  }
  // Thaw-leg poison: pause healthy, poison perf, thaw must still replay.
  {
    const p = page();
    const { win, clock, wall } = p;
    const start = wall.t;
    clock.t = 600; wall.t = start + 600;
    win.__truongpaper_set_paused(true);
    expect(p.animation.playState).toBe('paused');
    p.clock.fault = 'throw';
    expect(() => win.__truongpaper_set_paused(false)).not.toThrow();
    expect(p.animation.playState).toBe('running'); // replay ran despite the throw
    p.clock.fault = '';
    // Not latched: a fresh healthy pause toggles again.
    win.__truongpaper_set_paused(true);
    expect(p.animation.playState).toBe('paused');
  }
});

it('round-42 #93: clock poison at apply_web_adjustments — throw/NaN reads fall back to last bases, rate + media sync still commit', () => {
  for (const kind of ['both-throw', 'both-nan'] as const) {
    const p = page();
    const { win, clock, wall, date } = p;
    const start = wall.t;
    clock.t = 100; wall.t = start + 100;
    if (kind === 'both-throw') { clock.fault = 'throw'; wall.fault = 'throw'; }
    else { clock.t = Number.NaN; wall.t = Number.NaN; }
    // No throw escapes; the adjustment commits AND the rate sync below
    // the clock legs still runs (the old order threw after committing
    // lastAdjustments but before every sync).
    expect(() => win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 }), kind).not.toThrow();
    expect(p.playing.playbackRate, kind).toBe(2);
    expect(p.idle.playbackRate, kind).toBe(2);
    // Heal and advance: bases fell back to their initial values, so the
    // page clocks read (600-0)*2 — finite, scaled, no NaN poisoning.
    clock.fault = ''; wall.fault = '';
    clock.t = 600; wall.t = start + 600;
    expect(clock.now(), kind).toBe(1200);
    expect(date.now(), kind).toBe(start + 1200);
  }
});

it('round-42 #93: media addEventListener mid-loop throw — registrations roll back, element stays unmarked, retry installs all three exactly once', () => {
  const p = page();
  const el = new p.Media();
  const origAdd = el.addEventListener.bind(el) as (t: string, h: unknown, o?: unknown) => void;
  const origRemove = el.removeEventListener.bind(el) as (t: string, h: unknown, o?: unknown) => void;
  const addCalls: string[] = [];
  const removeCalls: string[] = [];
  let armed = true;
  el.addEventListener = ((type: string, handler: unknown, opts?: unknown) => {
    addCalls.push(type);
    if (armed && type === 'ended') { armed = false; throw new Error('ended listener exploded (round-42)'); }
    origAdd(type, handler, opts);
  }) as typeof el.addEventListener;
  el.removeEventListener = ((type: string, handler: unknown, opts?: unknown) => {
    removeCalls.push(type);
    origRemove(type, handler, opts);
  }) as typeof el.removeEventListener;
  el.paused = false;
  // First track attempt: 'pause' registers, 'ended' throws mid-loop.
  expect(() => p.fire('play', el, [el])).not.toThrow();
  expect(addCalls).toEqual(['pause', 'ended']); // 'emptied' never attempted
  // Rollback unregisters every name with the one handler (no partial
  // registration survives to double-deliver on the retry).
  expect(removeCalls).toEqual(['pause', 'ended', 'emptied']);
  // Retry (element was never marked tracked): all three install cleanly.
  addCalls.length = 0; removeCalls.length = 0;
  el.paused = false;
  expect(() => p.fire('play', el, [el])).not.toThrow();
  expect(addCalls).toEqual(['pause', 'ended', 'emptied']);
  expect(removeCalls).toEqual([]);
});

it('round-42 #93: shadow-root addEventListener throws — attachShadow wrap returns the root, remaining listeners still wire; scan twin likewise', () => {
  const p = page();
  const proto = p.FakeShadowRoot.prototype as unknown as { addEventListener: (t: string, h: unknown, o?: unknown) => void };
  const origAdd = proto.addEventListener;
  let armed = true;
  proto.addEventListener = function (this: unknown, type: string, handler: unknown, opts?: unknown) {
    if (armed && type === 'play') { armed = false; throw new Error('shadow play listener exploded (round-42)'); }
    return origAdd.call(this, type, handler, opts);
  };
  try {
    // Wrap path: the page's own attachShadow call must NOT lose the root
    // to a wiring throw, and the other two installs still land.
    const host = new p.FakeElement();
    let shadow!: InstanceType<typeof p.FakeShadowRoot>;
    expect(() => { shadow = host.attachShadow({ mode: 'open' }); }).not.toThrow();
    expect(host.shadowRoot).toBe(shadow);
    expect(shadow.handlers.get('play') ?? []).toHaveLength(0);
    expect(shadow.handlers.get('animationstart') ?? []).toHaveLength(1);
    expect(shadow.handlers.get('transitionrun') ?? []).toHaveLength(1);
    // Scan path twin: a pre-existing root wired by the observer scan
    // survives the same per-listener throw without escaping the scan.
    armed = true;
    const host2 = new p.FakeElement();
    const shadow2 = new p.FakeShadowRoot();
    host2.shadowRoot = shadow2;
    expect(() => p.mutationObservers[0].cb([{ addedNodes: [host2] }])).not.toThrow();
    expect(shadow2.handlers.get('play') ?? []).toHaveLength(0);
    expect(shadow2.handlers.get('animationstart') ?? []).toHaveLength(1);
    expect(shadow2.handlers.get('transitionrun') ?? []).toHaveLength(1);
  } finally {
    proto.addEventListener = origAdd;
  }
});

it('round-42 #93: shadow root where EVERY addEventListener throws — attachShadow still returns the root, root marked wired (no scan re-attempt storm)', () => {
  const p = page();
  const proto = p.FakeShadowRoot.prototype as unknown as { addEventListener: (t: string, h: unknown, o?: unknown) => void };
  const origAdd = proto.addEventListener;
  let attempts = 0;
  proto.addEventListener = function () { attempts += 1; throw new Error('shadow addEventListener exploded (round-42)'); };
  try {
    const host = new p.FakeElement();
    let shadow!: InstanceType<typeof p.FakeShadowRoot>;
    expect(() => { shadow = host.attachShadow({ mode: 'open' }); }).not.toThrow();
    expect(host.shadowRoot).toBe(shadow);
    expect(shadow.handlers.get('play') ?? []).toHaveLength(0);
    expect(attempts).toBe(3); // play + animationstart + transitionrun attempted
    // Marked wired after the attempts: a later scan insertion of the
    // same host does not re-attempt installs on the refusing root.
    expect(() => p.mutationObservers[0].cb([{ addedNodes: [host] }])).not.toThrow();
    expect(attempts).toBe(3);
  } finally {
    proto.addEventListener = origAdd;
  }
});

// ---------------------------------------------------------------------------
// Round-43 slice 93: volume descriptor faults, observer install latch,
// rAF immediate-throw / cancel-throw / thaw-throw, shadow prune
// removeEventListener throw, and clock VALUE recovery asserts.

it('round-43 #93: volume configurable:false — trap install skipped (native writes unscaled), syncMedia still drives the captured native accessors', async () => {
  const p = page(true, { volumeNonConfigurable: true });
  const { win, playing } = p;
  await playing.play();
  win.__truongpaper_set_volume(0.25);
  // syncMedia uses the descriptor captured at load (project level 1):
  expect(playing.outputLevel()).toBeCloseTo(0.25);
  // A page write lands NATIVELY (no trap records a project level):
  playing.volume = 0.6;
  expect(playing.outputLevel()).toBe(0.6);
  // Next host sync scales the ORIGINAL project level (1), proving the
  // trap never recorded 0.6 (a trapped write would read 0.6*0.5=0.3).
  win.__truongpaper_set_volume(0.5);
  expect(playing.outputLevel()).toBeCloseTo(0.5);
  // The preload itself survived: pause sweep + thaw replay still work.
  win.__truongpaper_set_paused(true);
  expect(playing.paused).toBe(true);
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(false);
});

it('round-43 #93: volume descriptor THROWS (getOwnPropertyDescriptor proxy trap) — preload degrades to no-trap/no-sync instead of unwinding', async () => {
  const p = page(true, { volumeDescriptorThrows: true });
  const { win, playing } = p;
  // Round-44 #93 harness fix witness: the fixtures sit ON the proxy
  // prototype chain, so BOTH instanceof checks hold — without this
  // they were false for the sandbox constructor and every
  // `instanceof HTMLMediaElement` gate in the preload skipped the
  // fixtures (the leg passed without exercising the wraps).
  expect(playing instanceof p.Media).toBe(true);
  expect(p.idle instanceof p.Media).toBe(true);
  await playing.play();
  // syncMedia is a no-op (volume descriptor read threw → null): the
  // host level never reaches the element.
  win.__truongpaper_set_volume(0.25);
  expect(playing.outputLevel()).toBe(1);
  // Page writes are native; the rest of the preload (wraps installed
  // after the volume block, via the forwarding proxy) still works.
  playing.volume = 0.6;
  expect(playing.outputLevel()).toBe(0.6);
  win.__truongpaper_set_paused(true);
  expect(playing.paused).toBe(true);
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(false);
  // Round-44 #93: the composedPath instanceof witness — a raw-playing
  // start while host-paused must be found by mediaFromEvent (which
  // gates on `instanceof HTMLMediaElement` = the sandbox proxy-proto
  // constructor) and re-paused by onPlay. With the fixtures off the
  // proxy chain this find returned null and the element kept sounding.
  win.__truongpaper_set_paused(true);
  playing.paused = false; // raw autoplay start under the host pause
  p.fire('play', playing, [playing]);
  expect(playing.paused).toBe(true);
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(false);
});

it('round-43 #93: MutationObserver CONSTRUCTOR throws once at install — latch stays clear, deferred retry installs, retry observer disconnects, later retries stay latched', () => {
  const p = page(true, { observerCtorThrows: 1 });
  const { win } = p;
  // Attempt 1's ctor refused before recording; only the deferred
  // retry observer (on document) exists.
  expect(p.mutationObservers).toHaveLength(1);
  const retry = p.mutationObservers[0];
  expect(retry.observe).toHaveBeenCalledTimes(1);
  // Fire the retry: install succeeds now (ctor healthy), the retry
  // observer disconnects, and the latch engages.
  retry.cb([]);
  expect(p.mutationObservers).toHaveLength(2);
  expect(retry.disconnect).toHaveBeenCalledTimes(1);
  expect(p.mutationObservers[1].observe).toHaveBeenCalledTimes(1);
  retry.cb([]);
  expect(p.mutationObservers).toHaveLength(2); // latched: no re-construction
  // The installed observer is live: an insertion scan wires a shadow
  // root and rate sync reaches its animation.
  const host = new p.FakeElement();
  const shadow = host.attachShadow({ mode: 'open' });
  const anim = {
    id: 'latch-ctor-anim', playState: 'running', playbackRate: 1,
    pause() { this.playState = 'paused'; }, play() { this.playState = 'running'; },
  };
  shadow.animations.push(anim);
  p.mutationObservers[1].cb([{ addedNodes: [host] }]);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(anim.playbackRate).toBe(2);
});

it('round-43 #93: observer OBSERVE throws once at install — attempt fails retryably (observer disconnected), latch clear until the deferred retry succeeds', () => {
  const p = page(true, { observerObserveThrows: 1 });
  expect(p.mutationObservers).toHaveLength(2); // failed attempt + retry observer
  const [failed, retry] = p.mutationObservers;
  expect(failed.observe).toHaveBeenCalledTimes(1);
  expect(failed.disconnect).toHaveBeenCalledTimes(1); // catch disconnects the refused observer
  retry.cb([]);
  expect(p.mutationObservers).toHaveLength(3); // main observer constructed + latched
  expect(retry.disconnect).toHaveBeenCalledTimes(1);
  retry.cb([]);
  expect(p.mutationObservers).toHaveLength(3); // latched
});

it('round-43 #93: documentElement getter THROWS at install — attempt fails before construction, latch clear; healing lets the deferred retry install exactly once', () => {
  const p = page(true, { throwingDocumentElementGetter: true });
  const { win } = p;
  // Only the deferred retry observer exists (the install read threw
  // before any main-observer construction).
  expect(p.mutationObservers).toHaveLength(1);
  const retry = p.mutationObservers[0];
  expect(retry.observe).toHaveBeenCalledTimes(1);
  p.documentElementFault.throws = false;
  retry.cb([]);
  expect(p.mutationObservers).toHaveLength(2);
  expect(retry.disconnect).toHaveBeenCalledTimes(1);
  retry.cb([]);
  expect(p.mutationObservers).toHaveLength(2); // latched
  // Live install: insertion scan + rate sync reach a shadow animation.
  const host = new p.FakeElement();
  const shadow = host.attachShadow({ mode: 'open' });
  const anim = {
    id: 'latch-docel-anim', playState: 'running', playbackRate: 1,
    pause() { this.playState = 'paused'; }, play() { this.playState = 'running'; },
  };
  shadow.animations.push(anim);
  p.mutationObservers[1].cb([{ addedNodes: [host] }]);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(anim.playbackRate).toBe(2);
});

it('round-43 #93: rAF real-callback IMMEDIATE throw — native request throws for a real function: registration rolls back, throw reaches the page, thaw does not resurrect it, retry works', () => {
  const p = page();
  const { win } = p;
  const cb = vi.fn();
  p.nativeRequest.mockImplementationOnce(() => { throw new Error('native rAF unavailable (round-43)'); });
  expect(() => win.requestAnimationFrame(cb)).toThrow(/native rAF unavailable \(round-43\)/);
  expect(p.pendingFrames.size).toBe(0);
  // Rolled back: a pause/thaw cycle must not deliver the dead entry.
  win.__truongpaper_set_paused(true);
  win.__truongpaper_set_paused(false);
  p.frame(100);
  expect(cb).not.toHaveBeenCalled();
  // A fresh request after the throw works normally.
  const id = win.requestAnimationFrame(cb);
  expect(typeof id).toBe('number');
  p.frame(200);
  expect(cb).toHaveBeenCalledExactlyOnceWith(200);
});

it('round-43 #93: frame-cancel throws — PAGE cancel site: native cancel throws, page call does not, entry still deleted (stale delivery inert)', async () => {
  const p = page();
  const { win, playing } = p;
  await playing.play();
  const cb = vi.fn();
  const id = win.requestAnimationFrame(cb);
  const [handle, nativeCb] = [...p.pendingFrames.entries()][0];
  p.nativeCancel.mockImplementationOnce(() => { throw new Error('native cancel exploded (round-43)'); });
  expect(() => win.cancelAnimationFrame(id)).not.toThrow();
  expect(p.nativeCancel).toHaveBeenCalledWith(handle);
  // The refused native cancel left the native callback pending, but
  // the preload entry is deleted: stale delivery must not fire it.
  nativeCb(100);
  expect(cb).not.toHaveBeenCalled();
  win.__truongpaper_set_paused(true);
  win.__truongpaper_set_paused(false);
  p.frame(200);
  expect(cb).not.toHaveBeenCalled();
});

it('round-43 #93: frame-cancel throws — PAUSE SWEEP site: first entry\'s cancel throws, remaining cancels + media pause still land, thaw redelivers both', async () => {
  const p = page();
  const { win, playing } = p;
  await playing.play();
  const cb1 = vi.fn();
  const cb2 = vi.fn();
  win.requestAnimationFrame(cb1);
  win.requestAnimationFrame(cb2);
  p.nativeCancel.mockImplementationOnce(() => { throw new Error('pause-sweep cancel exploded (round-43)'); });
  expect(() => win.__truongpaper_set_paused(true)).not.toThrow();
  expect(p.nativeCancel).toHaveBeenCalledTimes(2); // second entry still cancelled
  expect(playing.paused).toBe(true); // sweep continued past the throw
  expect(p.animation.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  p.frame(200);
  expect(cb1).toHaveBeenCalledExactlyOnceWith(200);
  expect(cb2).toHaveBeenCalledExactlyOnceWith(200);
});

it('round-43 #93: thaw rAF throw — first frame\'s reschedule throws at thaw: replay continues, entry retained for the next thaw', async () => {
  const p = page();
  const { win, playing } = p;
  await playing.play();
  const cb1 = vi.fn();
  const cb2 = vi.fn();
  win.requestAnimationFrame(cb1);
  win.requestAnimationFrame(cb2);
  win.__truongpaper_set_paused(true);
  p.nativeRequest.mockImplementationOnce(() => { throw new Error('thaw rAF unavailable (round-43)'); });
  expect(() => win.__truongpaper_set_paused(false)).not.toThrow();
  expect(playing.paused).toBe(false); // media replay not aborted by the frame throw
  expect(p.animation.playState).toBe('running');
  p.frame(200);
  expect(cb1).not.toHaveBeenCalled(); // its reschedule threw
  expect(cb2).toHaveBeenCalledExactlyOnceWith(200);
  // Retained entry: the next pause/thaw cycle (native healthy) delivers it.
  win.__truongpaper_set_paused(true);
  win.__truongpaper_set_paused(false);
  p.frame(300);
  expect(cb1).toHaveBeenCalledExactlyOnceWith(300);
  expect(cb2).toHaveBeenCalledTimes(1);
});

it('round-43 #93: shadow prune removeEventListener THROWS on one leg — remaining removals, second root, and rewire still land', () => {
  const p = page();
  const { win } = p;
  const mkRoot = (id: string) => {
    const host = new p.FakeElement();
    const shadow = host.attachShadow({ mode: 'open' });
    const anim = {
      id, playState: 'running', playbackRate: 1,
      pause() { this.playState = 'paused'; }, play() { this.playState = 'running'; },
    };
    shadow.animations.push(anim);
    return { host, shadow, anim };
  };
  const a = mkRoot('prune-throw-a');
  const b = mkRoot('prune-throw-b');
  p.mutationObservers[0].cb([{ addedNodes: [a.host, b.host] }]);
  expect(a.shadow.handlers.get('play')).toHaveLength(1);
  expect(b.shadow.handlers.get('play')).toHaveLength(1);
  // Root A's 'play' removal refuses; everything else must still land.
  const origRemove = a.shadow.removeEventListener.bind(a.shadow);
  a.shadow.removeEventListener = ((type: string, handler: (e: { target: unknown }) => void, options?: boolean | { capture?: boolean }) => {
    if (type === 'play') throw new Error('shadow removeEventListener exploded (round-43)');
    return origRemove(type, handler, options);
  }) as never;
  a.host.isConnected = false;
  b.host.isConnected = false;
  expect(() => p.mutationObservers[0].cb([])).not.toThrow();
  expect(a.shadow.handlers.get('animationstart') ?? []).toHaveLength(0); // remaining legs landed
  expect(a.shadow.handlers.get('transitionrun') ?? []).toHaveLength(0);
  expect(a.shadow.handlers.get('play')).toHaveLength(1); // refused removal honestly remains
  expect(b.shadow.handlers.get('play') ?? []).toHaveLength(0); // second root pruned fully
  expect(b.shadow.handlers.get('animationstart') ?? []).toHaveLength(0);
  // A is out of the walks despite the throw:
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
  expect(a.anim.playbackRate).toBe(1);
  // Heal + reinsert A: scan mark was forgotten, so it rewires and syncs again.
  a.shadow.removeEventListener = origRemove;
  a.host.isConnected = true;
  a.anim.playbackRate = 1;
  p.mutationObservers[0].cb([{ addedNodes: [a.host] }]);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(a.anim.playbackRate).toBe(2);
});

it('round-43 #93: clock VALUE asserts (pause/thaw poison) — per-leg fallbacks produce exact finite page-clock values after heal', () => {
  // Perf-leg poison at PAUSE (throw and NaN alike): the perf toggle
  // falls back to 0, so during the pause the page perf clock reads
  // exactly 0; the healthy DATE leg freezes at its exact toggle value.
  // After a healed thaw at t=1600 the accumulated perf delta is the
  // full 1600 (from the 0 fallback), so t=1700 reads perf=100 while
  // date reads start+700 (healthy 1000ms credit).
  for (const kind of ['perf-throw', 'perf-nan'] as const) {
    const p = page();
    const { win, clock, wall, date } = p;
    const start = wall.t;
    clock.t = 600; wall.t = start + 600;
    if (kind === 'perf-throw') clock.fault = 'throw'; else clock.t = Number.NaN;
    expect(() => win.__truongpaper_set_paused(true), kind).not.toThrow();
    clock.fault = ''; clock.t = 1600; wall.t = start + 1600;
    expect(clock.now(), `${kind} frozen perf`).toBe(0);
    expect(date.now(), `${kind} frozen date`).toBe(start + 600);
    win.__truongpaper_set_paused(false);
    clock.t = 1700; wall.t = start + 1700;
    expect(clock.now(), `${kind} thawed perf`).toBe(100);
    // The paused accumulator is SHARED by both legs: the perf leg's
    // 1600ms fallback credit also subtracts from the date timeline,
    // so the thawed date reads start+100 (not the healthy start+700).
    expect(date.now(), `${kind} thawed date`).toBe(start + 100);
  }
  // Date-leg poison at PAUSE: the PERF leg is healthy and freezes at
  // its exact toggle value; after the healed thaw both clocks read
  // exact values again (perf credit 1000). The date leg's during-pause
  // fallback value is not pinned beyond finiteness.
  for (const kind of ['date-throw', 'date-nan'] as const) {
    const p = page();
    const { win, clock, wall, date } = p;
    const start = wall.t;
    clock.t = 600; wall.t = start + 600;
    if (kind === 'date-throw') wall.fault = 'throw'; else wall.t = Number.NaN;
    expect(() => win.__truongpaper_set_paused(true), kind).not.toThrow();
    wall.fault = ''; clock.t = 1600; wall.t = start + 1600;
    expect(clock.now(), `${kind} frozen perf`).toBe(600);
    expect(Number.isFinite(date.now()), `${kind} frozen date finite`).toBe(true);
    win.__truongpaper_set_paused(false);
    clock.t = 1700; wall.t = start + 1700;
    expect(clock.now(), `${kind} thawed perf`).toBe(700);
    expect(date.now(), `${kind} thawed date`).toBe(start + 700);
  }
  // Thaw-perf poison (NaN and throw): the thaw delta falls back to 0 —
  // the paused stretch earns NO credit, so after heal the clocks read
  // the raw elapsed values exactly (the documented 0-delta fallback).
  for (const kind of ['thaw-perf-nan', 'thaw-perf-throw'] as const) {
    const p = page();
    const { win, clock, wall, date } = p;
    const start = wall.t;
    clock.t = 600; wall.t = start + 600;
    win.__truongpaper_set_paused(true);
    expect(p.animation.playState).toBe('paused');
    clock.t = 1600; wall.t = start + 1600;
    if (kind === 'thaw-perf-nan') clock.t = Number.NaN; else clock.fault = 'throw';
    expect(() => win.__truongpaper_set_paused(false), kind).not.toThrow();
    expect(p.animation.playState, kind).toBe('running');
    clock.fault = ''; clock.t = 1700; wall.t = start + 1700;
    expect(clock.now(), `${kind} perf`).toBe(1700);
    expect(date.now(), `${kind} date`).toBe(start + 1700);
  }
});

it('round-43 #93: clock VALUE asserts (single-leg + same-rate poison at adjustments) — poisoned leg keeps last bases, healthy leg recomputes, values exact after heal', () => {
  // Healthy bases first: speed 2 at t=100 (perf base 100/100,
  // date base start+100 @ start+100).
  const seedBases = (p: ReturnType<typeof page>, start: number) => {
    p.clock.t = 100; p.wall.t = start + 100;
    p.win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  };
  // Perf-only poison at the speed-3 change: perf bases stay at the
  // seeded values; the date leg recomputes at the change instant.
  {
    const p = page();
    const { win, clock, wall, date } = p;
    const start = wall.t;
    seedBases(p, start);
    clock.t = 600; wall.t = start + 600;
    clock.fault = 'throw';
    expect(() => win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 })).not.toThrow();
    expect(p.playing.playbackRate).toBe(3);
    clock.fault = ''; wall.t = start + 600;
    // perf: seeded base 100 + (600-100)*3 = 1600; date: recomputed
    // base (start+100) + (600-100)*2 = start+1100 at wall+600.
    expect(clock.now()).toBe(1600);
    expect(date.now()).toBe(start + 1100);
    clock.t = 700; wall.t = start + 700;
    expect(clock.now()).toBe(1900);
    expect(date.now()).toBe(start + 1400);
  }
  // Date-only poison at the speed-3 change: date bases stay seeded;
  // the perf leg recomputes at the change instant.
  {
    const p = page();
    const { win, clock, wall, date } = p;
    const start = wall.t;
    seedBases(p, start);
    clock.t = 600; wall.t = start + 600;
    wall.fault = 'throw';
    expect(() => win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 })).not.toThrow();
    expect(p.playing.playbackRate).toBe(3);
    wall.fault = ''; clock.t = 600;
    // perf: recomputed base 100+(600-100)*2=1100; date: seeded base
    // start+100 + (600-100)*3 = start+1600 at wall+600.
    expect(clock.now()).toBe(1100);
    expect(date.now()).toBe(start + 1600);
    clock.t = 700; wall.t = start + 700;
    expect(clock.now()).toBe(1400);
    expect(date.now()).toBe(start + 1900);
  }
  // Same-rate poison (both clocks, throw and NaN variants): the
  // adjustment is a clock no-op (next === rate) — bases untouched,
  // values after heal are exactly the seeded-base projections.
  for (const kind of ['both-throw', 'both-nan'] as const) {
    const p = page();
    const { win, clock, wall, date } = p;
    const start = wall.t;
    seedBases(p, start);
    clock.t = 600; wall.t = start + 600;
    if (kind === 'both-throw') { clock.fault = 'throw'; wall.fault = 'throw'; }
    else { clock.t = Number.NaN; wall.t = Number.NaN; }
    expect(() => win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 }), kind).not.toThrow();
    expect(p.playing.playbackRate, kind).toBe(2);
    clock.fault = ''; wall.fault = ''; clock.t = 600; wall.t = start + 600;
    expect(clock.now(), kind).toBe(1100);
    expect(date.now(), kind).toBe(start + 1100);
  }
});

// ---------------------------------------------------------------------------
// Round-44 slice 93: shadow-elements insertion (tracked/untracked),
// SMIL rAF throw arm/rearm, raw-playing paused play(), observer
// double-fault crosses, per-instance volume getter/setter throws,
// prototype seek trap × throwing playState, subframe throwing tagName.
// ---------------------------------------------------------------------------

it('round-44 #93: shadow elements insertion — TRACKED (wrapped play) and UNTRACKED (raw) media living ONLY in a wired shadow root are pause-swept, volume-synced and thaw-resumed via the shadow legs', async () => {
  const p = page();
  const { win } = p;
  const host = new p.FakeElement();
  const shadow = host.attachShadow({ mode: 'open' });
  // Tracked: started through the wrapped play() (trackMedia).
  const tracked = new p.Media();
  await tracked.play();
  expect(tracked.paused).toBe(false);
  // Untracked: raw autoplay start, never through play() — only the
  // wired-root query legs can ever reach it.
  const untracked = new p.Media();
  untracked.paused = false;
  shadow.elements.push(tracked, untracked);
  // Preconditions: NEITHER element is in the document fixture set
  // (the existing shadow legs reuse the document fixtures, so their
  // asserts pass through the document query even with the shadow
  // legs deleted — these asserts are meaningful only because the
  // document leg cannot reach either element).
  expect(p.document.querySelectorAll('video')).not.toContain(tracked);
  expect(p.document.querySelectorAll('video')).not.toContain(untracked);
  expect(shadow.querySelectorAll('video')).toEqual(expect.arrayContaining([tracked, untracked]));
  // Insertion records targeting the wired shadow root.
  p.mutationObservers[0].cb([{ target: shadow, removedNodes: [], addedNodes: [tracked, untracked] }]);
  // Volume sweep reaches the untracked element ONLY via the shadow leg.
  win.__truongpaper_set_volume(0.5);
  expect(tracked.outputLevel()).toBeCloseTo(0.5);
  expect(untracked.outputLevel(), 'untracked shadow media volume-synced').toBeCloseTo(0.5);
  // Host pause sweep: both frozen (deleting the shadow-root pause leg
  // would leave the untracked element sounding through the pause).
  win.__truongpaper_set_paused(true);
  expect(tracked.paused).toBe(true);
  expect(untracked.paused, 'untracked shadow media pause-swept').toBe(true);
  // Thaw: pauseMedia recorded intent for BOTH (tracked via play(),
  // untracked via the sweep) — both replay.
  win.__truongpaper_set_paused(false);
  expect(tracked.paused).toBe(false);
  expect(untracked.paused, 'untracked shadow media thaw-resumed').toBe(false);
});

it('round-44 #93: SMIL stepper rAF throw — ARM falls back to the 16ms timer and recovers to rAF; RE-ARM throw inside step falls back and stepping continues', () => {
  const p = page();
  const { win, clock, frame } = p;
  const svg = p.makeSvg(10);
  p.documentSvgs.push(svg);
  const timer16 = () => [...p.timerHandles.entries()].reverse().find(([, e]) => e.delay === 16);
  // ARM leg: the very first schedule (from the rate change) throws in
  // native rAF — guarded scheduleStep must arm the timer fallback
  // instead of escaping or killing the stepper.
  p.nativeRequest.mockImplementationOnce(() => { throw new Error('native rAF unavailable (round-44 arm)'); });
  expect(() => win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 })).not.toThrow();
  expect(p.pendingFrames.size).toBe(0);
  const armed = timer16();
  expect(armed, '16ms timer fallback armed').toBeTruthy();
  // Timer fire: baseline stamp from the perf clock (no setTime yet),
  // re-arm now healthy goes back to rAF.
  clock.t = 1000;
  p.fireTimerHandle(armed![0]);
  expect(svg.setTimeCalls).toEqual([]);
  expect(p.pendingFrames.size).toBe(1);
  frame(1500);
  expect(svg.setTimeCalls).toEqual([10.5]);
  // RE-ARM leg: the throw lands on the re-arm INSIDE step (handle
  // already cleared) — the step itself still lands, then the timer
  // fallback carries the next step.
  p.nativeRequest.mockImplementationOnce(() => { throw new Error('native rAF unavailable (round-44 rearm)'); });
  frame(2000);
  expect(svg.setTimeCalls).toEqual([10.5, 11]);
  expect(p.pendingFrames.size).toBe(0);
  const rearmed = timer16();
  expect(rearmed, 're-arm fell back to the 16ms timer').toBeTruthy();
  clock.t = 2500;
  p.fireTimerHandle(rearmed![0]); // step(2500): dt 0.5 → +0.5
  expect(svg.setTimeCalls).toEqual([10.5, 11, 11.5]);
  expect(p.pendingFrames.size).toBe(1); // healthy again → rAF
  frame(3000);
  expect(svg.setTimeCalls).toEqual([10.5, 11, 11.5, 12]);
});

it('round-44 #93: raw-playing element + play() while host-paused — the wrapped play freezes it now (pauseMedia) and records deferred intent; thaw replays', async () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_set_paused(true);
  // Raw autoplay start under the host pause (bypasses the wrap, so
  // untracked and sounding straight through the pause).
  const el = new p.Media();
  el.paused = false;
  expect(el.paused).toBe(false);
  // The page then calls play(): the wrap tracks it, and because it is
  // ALREADY playing, pauseMedia freezes it immediately and records
  // the deferred intent; play() resolves without the native call.
  await expect(el.play()).resolves.toBeUndefined();
  expect(el.paused, 'already-playing element frozen by the wrapped play()').toBe(true);
  // Control: a second raw element that never calls play() is never
  // frozen or tracked — it keeps sounding through the pause/thaw.
  const control = new p.Media();
  control.paused = false;
  win.__truongpaper_set_paused(false);
  expect(el.paused, 'deferred intent replays at thaw').toBe(false);
  expect(control.paused, 'never-play()ed raw element untouched').toBe(false);
});

it('round-44 #93: observer DOUBLE-Fault cross A — ctor throws once AND observe throws once: latch stays clear through both, deferred retry still installs exactly once', () => {
  const p = page(true, { observerCtorThrows: 1, observerObserveThrows: 1 });
  // Attempt 1: ctor refused (nothing recorded). Retry observer: ctor
  // healthy (recorded), but its observe(document) is the first observe
  // call — refuses. Neither fault latches the install.
  expect(p.mutationObservers).toHaveLength(1);
  const retry = p.mutationObservers[0];
  expect(retry.observe).toHaveBeenCalledTimes(1);
  // The retry callback: both fault budgets are spent, install lands.
  retry.cb([]);
  expect(p.mutationObservers).toHaveLength(2);
  expect(retry.disconnect).toHaveBeenCalledTimes(1);
  expect(p.mutationObservers[1].observe).toHaveBeenCalledTimes(1);
  retry.cb([]);
  expect(p.mutationObservers).toHaveLength(2); // latched
  // Live: insertion scan + rate sync reach a shadow animation.
  const host = new p.FakeElement();
  const shadow = host.attachShadow({ mode: 'open' });
  const anim = { id: 'x-a-anim', playState: 'running', playbackRate: 1, pause() { this.playState = 'paused'; }, play() { this.playState = 'running'; } };
  shadow.animations.push(anim);
  p.mutationObservers[1].cb([{ addedNodes: [host] }]);
  p.win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(anim.playbackRate).toBe(2);
});

it('round-44 #93: observer DOUBLE-Fault cross B — observe throws once AND documentElement getter throws at install: retry installs only after BOTH heal', () => {
  const p = page(true, { observerObserveThrows: 1, throwingDocumentElementGetter: true });
  // Attempt 1 died on the documentElement read (before any ctor);
  // the retry observer exists but its observe(document) refused too.
  expect(p.mutationObservers).toHaveLength(1);
  const retry = p.mutationObservers[0];
  // Healing only the observe budget is not enough: retryInstall reads
  // documentElement again — still throwing, so still no main observer,
  // and the retry observer is NOT disconnected (it stays armed).
  retry.cb([]);
  expect(p.mutationObservers).toHaveLength(1);
  expect(retry.disconnect).not.toHaveBeenCalled();
  // Heal the getter too: the same retry observer now installs.
  p.documentElementFault.throws = false;
  retry.cb([]);
  expect(p.mutationObservers).toHaveLength(2);
  expect(retry.disconnect).toHaveBeenCalledTimes(1);
  retry.cb([]);
  expect(p.mutationObservers).toHaveLength(2); // latched
});

it('round-44 #93: observer DOUBLE-Fault cross C — ctor throws TWICE (initial + retry observer construction): DOMContentLoaded backstop installs exactly once', () => {
  const p = page(true, { observerCtorThrows: 2 });
  // Attempt 1 ctor refused; the retry observer's ctor ALSO refused —
  // nothing recorded at all, but the DCL backstop stays registered.
  expect(p.mutationObservers).toHaveLength(0);
  p.fire('DOMContentLoaded', p.document);
  expect(p.mutationObservers).toHaveLength(1);
  expect(p.mutationObservers[0].observe).toHaveBeenCalledWith(p.root, { childList: true, subtree: true });
  p.fire('DOMContentLoaded', p.document);
  expect(p.mutationObservers).toHaveLength(1); // latched, no re-construction
  // Live install: insertion scan + rate sync reach a shadow animation.
  const host = new p.FakeElement();
  const shadow = host.attachShadow({ mode: 'open' });
  const anim = { id: 'x-c-anim', playState: 'running', playbackRate: 1, pause() { this.playState = 'paused'; }, play() { this.playState = 'running'; } };
  shadow.animations.push(anim);
  p.mutationObservers[0].cb([{ addedNodes: [host] }]);
  p.win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(anim.playbackRate).toBe(2);
});

it('round-44 #93: per-instance volume THROWING GETTER — syncMedia skips only that element (no escape, no recorded level); healing re-syncs from the project level', async () => {
  const p = page();
  const { win, playing } = p;
  const el = new p.Media();
  let lvl = 0.8;
  const healGetter = () => Object.defineProperty(el, 'level', { configurable: true, get: () => lvl, set: (v: number) => { lvl = v; } });
  healGetter();
  Object.defineProperty(el, 'level', {
    configurable: true,
    get: () => { throw new Error('level getter exploded44'); },
    set: (v: number) => { lvl = v; },
  });
  // trackMedia → syncMedia: the captured native getter throws inside
  // the guard — play() still resolves and the element plays.
  await expect(el.play()).resolves.toBeUndefined();
  expect(el.paused).toBe(false);
  // A page read through the trap reaches the same throwing native get.
  expect(() => { void el.volume; }).toThrow('level getter exploded44');
  // Host volume sweep: no escape, the OTHER element still syncs, this
  // element's level is untouched (nothing recorded off a throwing read).
  expect(() => win.__truongpaper_set_volume(0.5)).not.toThrow();
  expect(playing.outputLevel()).toBeCloseTo(0.5);
  expect(lvl).toBe(0.8);
  // Heal: the next sync records project level 0.8 and scales it (×0.5).
  healGetter();
  win.__truongpaper_set_volume(0.5);
  expect(lvl).toBeCloseTo(0.4);
});

it('round-44 #93: per-instance volume THROWING SETTER — syncMedia records the project level but the write is skipped (no escape); a trap write still records, heal scales the recorded level', async () => {
  const p = page();
  const { win, playing } = p;
  const el = new p.Media();
  let lvl = 0.8;
  Object.defineProperty(el, 'level', { configurable: true, get: () => lvl, set: (v: number) => { lvl = v; } });
  Object.defineProperty(el, 'level', {
    configurable: true,
    get: () => lvl,
    set: () => { throw new Error('level setter exploded44'); },
  });
  await expect(el.play()).resolves.toBeUndefined();
  expect(el.paused).toBe(false);
  expect(() => win.__truongpaper_set_volume(0.5)).not.toThrow();
  expect(playing.outputLevel()).toBeCloseTo(0.5);
  expect(lvl).toBe(0.8); // the throwing setter never landed a level
  // A page write through the trap records the PROJECT level (0.3) even
  // though syncMedia's write throws inside its guard — the write itself
  // must not escape.
  expect(() => { el.volume = 0.3; }).not.toThrow();
  expect(lvl).toBe(0.8);
  // Heal the setter: the next host sync scales the RECORDED 0.3 (×0.5),
  // proving the trap recorded it despite the skipped write.
  Object.defineProperty(el, 'level', { configurable: true, get: () => lvl, set: (v: number) => { lvl = v; } });
  win.__truongpaper_set_volume(0.5);
  expect(lvl).toBeCloseTo(0.15);
});

it('round-44 #93: prototype seek trap × throwing playState CROSS — a never-swept stray whose playState getter throws is still re-paused + rate-synced by the PROTOTYPE trap', () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  win.__truongpaper_set_paused(true);
  // Fresh strays created AFTER the pause (never swept — per-instance
  // traps cannot exist), each with a throwing playState getter (setter
  // stores, so the native seek's own playState write still lands).
  const makePoisoned = () => {
    const anim = new p.FakeAnimation();
    expect(Object.hasOwn(anim, 'currentTime')).toBe(false);
    expect(Object.hasOwn(anim, 'startTime')).toBe(false);
    expect(Object.hasOwn(anim, 'timeline')).toBe(false);
    let level = 'running';
    Object.defineProperty(anim, 'playState', {
      configurable: true,
      get: () => { throw new Error('playState getter exploded44'); },
      set: (v: string) => { level = v; },
    });
    return {
      anim,
      heal: () => Object.defineProperty(anim, 'playState', { configurable: true, writable: true, value: level }),
    };
  };
  // currentTime prototype trap × throwing playState.
  const ct = makePoisoned();
  expect(() => { ct.anim.currentTime = 4200; }).not.toThrow();
  expect(ct.anim.currentTime).toBe(4200); // native seek landed
  ct.heal();
  expect(ct.anim.playState).toBe('paused'); // prototype trap re-paused it
  expect(ct.anim.playbackRate).toBe(2);
  // startTime prototype trap × throwing playState (isolated stray).
  const st = makePoisoned();
  expect(() => { st.anim.startTime = 250; }).not.toThrow();
  expect(st.anim.startTime).toBe(250);
  st.heal();
  expect(st.anim.playState).toBe('paused');
  expect(st.anim.playbackRate).toBe(2);
});

it('round-44 #93: subframe sync — a THROWING tagName getter on a container before the iframe does not skip the iframe (per-node guard)', () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_set_volume(0.6);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
  win.__truongpaper_set_paused(true);
  const good = p.makeIframe();
  const bad = new p.FakeElement();
  Object.defineProperty(bad, 'tagName', {
    configurable: true,
    get: () => { throw new Error('tagName exploded44'); },
  });
  bad.children.push(good);
  const container = new p.FakeElement();
  container.children.push(bad);
  expect(() => { void (bad as unknown as { tagName: unknown }).tagName; }).toThrow('tagName exploded44');
  expect(good.loadHandlerCount()).toBe(0);
  expect(() => p.mutationObservers[0].cb([{ target: p.root, removedNodes: [], addedNodes: [container] }])).not.toThrow();
  // The walk treated the throwing node as a non-iframe and CONTINUED
  // into its children: the good iframe is insertion-synced with the
  // current host state (paused/volume/adjustments all applied).
  expect(good.loadHandlerCount()).toBe(1);
  expect(good.state?.paused).toBe(true);
  expect(good.state?.volume).toBe(0.6);
  expect(good.state?.adjustments).toMatchObject({ playbackSpeed: 3 });
});

it('round-45 #93: connect statechange registration throws (and missing addEventListener) — master routing still runs, connect returns destination', () => {
  const { win, AudioNode } = page();
  win.__truongpaper_set_volume(0.5);
  // Throwing registration: master is built+registered before the
  // guarded addEventListener, so the node->master hop must still run
  // and the failure must not escape connect to the page.
  const master = { gain: { value: 1 } };
  let gainCreations = 0;
  const throwingCtx = {
    destination: {},
    state: 'running',
    createGain: vi.fn(() => { gainCreations += 1; return master; }),
    addEventListener: vi.fn(() => { throw new Error('statechange registration exploded45'); }),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  const node = new AudioNode(throwingCtx);
  AudioNode.nativeConnect.mockClear();
  const port = { name: 'port45' };
  expect(node.connect(throwingCtx.destination, port)).toBe(throwingCtx.destination);
  expect(gainCreations).toBe(1);
  expect(AudioNode.nativeConnect.mock.calls).toEqual([[throwingCtx.destination], [master, port]]);
  // Second connect reuses the registered master (registration failure
  // did not lose the masterNodes entry).
  expect(node.connect(throwingCtx.destination)).toBe(throwingCtx.destination);
  expect(gainCreations).toBe(1);
  // Missing addEventListener entirely: same guarded outcome.
  const bareCtx = {
    destination: {},
    state: 'running',
    createGain: vi.fn(() => { gainCreations += 1; return master; }),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  const bareNode = new AudioNode(bareCtx);
  expect(bareNode.connect(bareCtx.destination)).toBe(bareCtx.destination);
  expect(gainCreations).toBe(2);
});

it('round-45 #93: connect + statechange callback under a THROWING state getter — suspend attempted while paused, callback body never escapes, closed cleanup recovers after heal', () => {
  const { win, AudioNode } = page();
  const master = { gain: { value: 1 } };
  let gainCreations = 0;
  let level = 'running';
  let throwing = true;
  const stateListeners: Array<() => void> = [];
  const ctx: Record<string, unknown> = {
    destination: {},
    createGain: vi.fn(() => { gainCreations += 1; return master; }),
    addEventListener: vi.fn((_type: string, cb: () => void) => { stateListeners.push(cb); }),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  Object.defineProperty(ctx, 'state', {
    configurable: true,
    get: () => { if (throwing) throw new Error('state getter exploded45'); return level; },
    set: (v: string) => { level = v; },
  });
  win.__truongpaper_set_paused(true);
  const node = new AudioNode(ctx);
  AudioNode.nativeConnect.mockClear();
  // While paused with an unreadable state: treated as running, so the
  // host suspend is attempted and the node->master hop still runs —
  // and none of it throws out of connect.
  expect(() => node.connect(ctx.destination)).not.toThrow();
  expect(ctx.suspend).toHaveBeenCalledTimes(1);
  expect(AudioNode.nativeConnect.mock.calls).toEqual([[ctx.destination], [master]]);
  expect(stateListeners).toHaveLength(1);
  // Firing statechange while the getter still throws: the callback
  // body is guarded — nothing escapes into the dispatcher.
  expect(() => { for (const cb of stateListeners) cb(); }).not.toThrow();
  // Heal to 'closed' and fire again: cleanup drops the master, so the
  // next connect builds a fresh one.
  throwing = false;
  level = 'closed';
  for (const cb of stateListeners) cb();
  level = 'running';
  const node2 = new AudioNode(ctx);
  expect(() => node2.connect(ctx.destination)).not.toThrow();
  expect(gainCreations).toBe(2);
});

it('round-45 #93: source-reset multi-record continuation — a hostile first record (throwing addedNodes) does not abort later records’ <source>-reset legs', async () => {
  const p = page();
  const { win, idle, playing } = p;
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  const source = new p.FakeSourceElement();
  source.parentNode = idle;
  const hostile: { target: typeof idle; removedNodes: unknown[] } = { target: idle, removedNodes: [] };
  Object.defineProperty(hostile, 'addedNodes', {
    configurable: true,
    enumerable: true,
    get() { throw new Error('addedNodes exploded45'); },
  });
  const good = { target: idle, addedNodes: [source], removedNodes: [] };
  expect(() => p.mutationObservers[0].cb([hostile, good] as never)).not.toThrow();
  win.__truongpaper_set_paused(false);
  // The good record's reset leg ran despite the hostile first record:
  // idle's deferred play was discarded; the control replays.
  expect(idle.paused).toBe(true);
  expect(playing.paused).toBe(false);
});

it('round-45 #93: observer addedNodes multi-record leg — a hostile first record does not abort later records’ shadow scans', () => {
  const p = page();
  const { win } = p;
  const host = new p.FakeElement();
  const shadow = host.attachShadow({ mode: 'open' });
  const shadowAnim = {
    id: 'shadow-anim45',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  shadow.animations.push(shadowAnim);
  const hostile: { target: unknown; removedNodes: unknown[] } = { target: new p.FakeElement(), removedNodes: [] };
  Object.defineProperty(hostile, 'addedNodes', {
    configurable: true,
    enumerable: true,
    get() { throw new Error('addedNodes exploded45'); },
  });
  expect(() => p.mutationObservers[0].cb([hostile, { target: new p.FakeElement(), addedNodes: [host] }] as never)).not.toThrow();
  // The good record's added host was scanned + wired despite the
  // hostile first record: its shadow animations join the sync sweep.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(shadowAnim.playbackRate).toBe(2);
  win.__truongpaper_set_paused(true);
  expect(shadowAnim.playState).toBe('paused');
});

it('round-45 #93: nested callHostSuspend — token save/restore keeps the outer host suspend classifying later direct suspends as host (not page) suspends', async () => {
  const p = page();
  const { win } = p;
  type CtxInstance = InstanceType<typeof p.FakeAudioContext>;
  const Ctx = win.AudioContext as unknown as new () => CtxInstance;
  win.__truongpaper_set_paused(true);
  // D: constructed while paused -> host-suspended set + suspended.
  const D = new Ctx();
  expect(D.state).toBe('suspended');
  expect(D.suspendCalls).toBe(1);
  const A = new Ctx();
  expect(A.state).toBe('suspended');
  const protoSuspend = p.FakeAudioContext.prototype.suspend;
  let B: CtxInstance | null = null;
  // Synchronous override: the host token covers the synchronous prefix
  // of suspend() (callHostSuspend's finally restores it as soon as
  // suspend() returns its promise), so the nested work must happen
  // before any await — exactly like a page suspend() implementation
  // that synchronously connects/constructs other contexts.
  (A as unknown as { suspend: () => Promise<void> }).suspend = () => {
    const selfResult = protoSuspend.call(A);
    // Nested host suspend: constructing B while paused runs
    // callHostSuspend(B) nested inside this outer callHostSuspend(A).
    B = new Ctx();
    // Still inside the OUTER host suspend's synchronous execution:
    // this direct suspend of D must be classified as host-side (token
    // restored by the nested call's finally), NOT recorded as a page
    // suspend. A finally-clears-token mutant misclassifies it here.
    const dResult = D.suspend();
    return Promise.all([selfResult, dResult]).then(() => undefined);
  };
  // Re-arm A as running so the connect-while-paused leg re-suspends it
  // through the override above.
  (A as unknown as { state: string }).state = 'running';
  const node = new p.AudioNode(A);
  node.connect(A.destination);
  // Flush the override's awaits (proto suspend -> nested ctor -> D suspend).
  for (let i = 0; i < 6; i += 1) await Promise.resolve();
  expect(B).not.toBeNull();
  expect((B as unknown as CtxInstance).state).toBe('suspended');
  expect(D.suspendCalls).toBe(2); // ctor suspend + the direct in-flight suspend
  win.__truongpaper_set_paused(false);
  await Promise.resolve();
  // Thaw resumes the whole host set; D was never page-recorded, so the
  // nested-token misclassification (thaw skips D) cannot happen.
  expect(D.resumeCalls).toBe(1);
  expect(D.state).toBe('running');
  expect((B as unknown as CtxInstance).resumeCalls).toBe(1);
  expect(A.resumeCalls).toBe(1);
});

it('round-46 #93: ended-deferred-restart POSITIVE — play() while ended records restart intent; thaw seeks 0 + plays (direct, detach/reattach while paused, and throwing-seek sub-leg)', async () => {
  const p = page();
  const { win, playing } = p;
  const observer = p.mutationObservers[0];
  const ct = (el: InstanceType<typeof p.Media>) => el as unknown as { currentTime: number };
  // Phase A — direct positive: ended element, play() issued while host-paused.
  {
    const el = new p.Media();
    el.tagName = 'VIDEO';
    el.ended = true;
    ct(el).currentTime = 99;
    win.__truongpaper_set_paused(true);
    await playing.play(); // control
    await el.play(); // deferred restart intent (ended at play time)
    expect(el.paused).toBe(true); // suppressed while paused, no seek yet
    expect(ct(el).currentTime).toBe(99);
    win.__truongpaper_set_paused(false);
    // Thaw: seek-to-0 FIRST, then play — a plain play() at the end would
    // stay spent/ended, and skipping ended media would lose the restart.
    expect(ct(el).currentTime).toBe(0);
    expect(el.paused).toBe(false);
    expect(playing.paused).toBe(false); // control replayed
    // Round-47 #93 seek-order: the native play() saw currentTime 0 (the
    // seek landed BEFORE the play call, recorded by the fake at entry).
    expect(el.playCurrentTimes).toEqual([0]);
  }
  // Phase B — detach/reattach while paused must KEEP the restart flag:
  // removal parks the intent, reinsertion while still paused rejoins the
  // thaw replay with the flag intact (not cleared as spent ended media).
  {
    const el = new p.Media();
    el.tagName = 'VIDEO';
    el.ended = true;
    ct(el).currentTime = 77;
    win.__truongpaper_set_paused(true);
    await playing.play();
    await el.play(); // ended-deferred restart intent
    el.isConnected = false;
    observer.cb([{ target: p.root, addedNodes: [], removedNodes: [el] }] as never); // park detached-resume
    el.isConnected = true;
    observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never); // reattach, still paused
    expect(el.paused).toBe(true); // reattach while paused does not restart yet
    expect(ct(el).currentTime).toBe(77);
    win.__truongpaper_set_paused(false);
    expect(ct(el).currentTime).toBe(0); // restart survived the detach park
    expect(el.paused).toBe(false);
    // Round-48 #93 seek-order: the thaw's native play() also saw
    // currentTime 0 (seek landed BEFORE play, recorded at entry).
    expect(el.playCurrentTimes).toEqual([0]);
    expect(playing.paused).toBe(false);
  }
  // Phase C — negative control: deferred play recorded while NOT ended,
  // element ends afterwards (no play-while-ended): the park alone must
  // NOT manufacture restart intent — thaw skips it, no seek.
  {
    const el = new p.Media();
    el.tagName = 'VIDEO';
    el.ended = false;
    ct(el).currentTime = 66;
    win.__truongpaper_set_paused(true);
    await playing.play();
    await el.play(); // deferred intent WITHOUT the restart flag
    el.ended = true; // ends while paused, no further play()
    el.isConnected = false;
    observer.cb([{ target: p.root, addedNodes: [], removedNodes: [el] }] as never);
    el.isConnected = true;
    observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never);
    win.__truongpaper_set_paused(false);
    expect(ct(el).currentTime).toBe(66); // no restart seek
    expect(el.paused).toBe(true); // skipped as spent ended media
    expect(playing.paused).toBe(false);
  }
  // Phase D — throwing-seek sub-leg: the thaw seek throws, but the play
  // must still run (the seek is guarded separately; native play() on an
  // ended element restarts in real engines).
  {
    const el = new p.Media();
    el.tagName = 'VIDEO';
    el.ended = true;
    let seekAttempts = 0;
    Object.defineProperty(el, 'currentTime', {
      configurable: true,
      enumerable: true,
      get: () => 55,
      set: () => { seekAttempts += 1; throw new Error('seek exploded46'); },
    });
    win.__truongpaper_set_paused(true);
    await playing.play();
    await el.play(); // ended-deferred restart intent
    win.__truongpaper_set_paused(false);
    expect(seekAttempts).toBe(1); // the throwing seek was attempted once
    expect(el.paused).toBe(false); // …and the play still landed
    // Round-48 #93 seek-order record: native play ran at the
    // pre-seek position (the seek threw, guarded separately).
    expect(el.playCurrentTimes).toEqual([55]);
    expect(playing.paused).toBe(false);
  }
});

it('round-46 #93: wrapped play() with a THROWING ended getter — no escape into the page, throw counts as not-ended (no restart flag)', async () => {
  const p = page();
  const { win, playing } = p;
  const ct = (el: InstanceType<typeof p.Media>) => el as unknown as { currentTime: number };
  const armThrowingEnded = (el: InstanceType<typeof p.Media>) => {
    Object.defineProperty(el, 'ended', {
      configurable: true,
      enumerable: true,
      get() { throw new Error('ended getter exploded46'); },
    });
  };
  // Phase A — heal to ENDED before thaw: if the throwing read had been
  // counted as ended-at-play, the restart flag would seek+play here;
  // correctly it counts as not-ended, so ended media is skipped, no seek.
  {
    const el = new p.Media();
    el.tagName = 'VIDEO';
    ct(el).currentTime = 55;
    armThrowingEnded(el);
    expect(() => el.ended).toThrow(/ended getter exploded46/); // precondition: the getter really throws
    win.__truongpaper_set_paused(true);
    await playing.play();
    await expect(el.play()).resolves.toBeUndefined(); // guarded read: play() does not throw into the page
    expect(el.paused).toBe(true); // deferred intent recorded, suppressed while paused
    delete (el as unknown as Record<string, unknown>).ended;
    el.ended = true; // heal: now genuinely ended, but no restart intent was recorded
    win.__truongpaper_set_paused(false);
    expect(ct(el).currentTime).toBe(55); // no restart seek
    expect(el.paused).toBe(true); // skipped as spent ended media
    expect(playing.paused).toBe(false);
  }
  // Phase B — heal to NOT ended before thaw: the deferred intent recorded
  // under the throwing getter still replays normally (no seek).
  {
    const el = new p.Media();
    el.tagName = 'VIDEO';
    ct(el).currentTime = 44;
    armThrowingEnded(el);
    win.__truongpaper_set_paused(true);
    await playing.play();
    await expect(el.play()).resolves.toBeUndefined();
    delete (el as unknown as Record<string, unknown>).ended;
    el.ended = false;
    win.__truongpaper_set_paused(false);
    expect(el.paused).toBe(false); // replayed at thaw
    expect(ct(el).currentTime).toBe(44); // normal replay: no restart seek
    expect(playing.paused).toBe(false);
  }
});

it('round-46 #93: removal-fingerprint spare POSITIVE — post-removal play() with another source present survives the removal reset leg; contains/empty-snapshot controls discard', async () => {
  const p = page();
  const { win, playing } = p;
  const observer = p.mutationObservers[0];
  // Phase A — POSITIVE spare (mirrors the round-33 append leg): the
  // removed source is gone from children BEFORE play() records intent,
  // and another source remains (positive snapshot evidence), so the
  // play-time snapshot {keep} proves a post-removal recording and the
  // removal reset leg spares it.
  {
    const el = new p.Media();
    el.tagName = 'VIDEO';
    const keep = new p.FakeSourceElement();
    keep.parentNode = el;
    const gone = new p.FakeSourceElement();
    gone.parentNode = el;
    el.children.push(keep, gone);
    win.__truongpaper_set_paused(true);
    await playing.play(); // control
    el.children.splice(el.children.indexOf(gone), 1); // removal lands before the play
    await el.play(); // snapshot {keep}: size > 0, does not contain `gone`
    expect(el.paused).toBe(true); // suppressed while paused
    observer.cb([{ target: el, addedNodes: [], removedNodes: [gone] }] as never);
    win.__truongpaper_set_paused(false);
    expect(el.paused).toBe(false); // SPARED: post-removal intent replayed at thaw
    expect(playing.paused).toBe(false);
  }
  // Phase B — CONTAINS control: play() recorded while `gone` was still
  // in the snapshot, so the removal leg must DISCARD (no spare).
  {
    const el = new p.Media();
    el.tagName = 'VIDEO';
    const keep = new p.FakeSourceElement();
    keep.parentNode = el;
    const gone = new p.FakeSourceElement();
    gone.parentNode = el;
    el.children.push(keep, gone);
    win.__truongpaper_set_paused(true);
    await playing.play();
    await el.play(); // snapshot {keep, gone} — contains the removed node
    el.children.splice(el.children.indexOf(gone), 1);
    observer.cb([{ target: el, addedNodes: [], removedNodes: [gone] }] as never);
    win.__truongpaper_set_paused(false);
    expect(el.paused).toBe(true); // NOT replayed: snapshot contains the removed source
    expect(playing.paused).toBe(false);
  }
  // Phase C — EMPTY-snapshot control: no source in the snapshot at play
  // proves nothing about the removed node (the play may precede the
  // removal) — the spare requires positive evidence, so DISCARD.
  {
    const el = new p.Media();
    el.tagName = 'VIDEO';
    const gone = new p.FakeSourceElement();
    gone.parentNode = el;
    win.__truongpaper_set_paused(true);
    await playing.play();
    await el.play(); // snapshot {} — empty
    observer.cb([{ target: el, addedNodes: [], removedNodes: [gone] }] as never);
    win.__truongpaper_set_paused(false);
    expect(el.paused).toBe(true); // NOT replayed: empty snapshot never spares
    expect(playing.paused).toBe(false);
  }
  // Phase D — removal CONTAINS-control (subtree): the removed node is a
  // container whose subtree contains the tracked media — the drop walk
  // must find and park the descendant's deferred intent, so a
  // reinsertion of the subtree while paused restores it for the thaw.
  {
    const inner = new p.Media();
    inner.tagName = 'VIDEO';
    win.__truongpaper_set_paused(true);
    await playing.play();
    await inner.play(); // deferred intent
    const box = { children: [inner] };
    inner.isConnected = false;
    observer.cb([{ target: p.root, addedNodes: [], removedNodes: [box] }] as never); // subtree removal parks inner
    inner.isConnected = true;
    observer.cb([{ target: p.root, addedNodes: [box], removedNodes: [] }] as never); // subtree reinsertion, still paused
    expect(inner.paused).toBe(true); // restored as deferred intent, not yet played
    win.__truongpaper_set_paused(false);
    expect(inner.paused).toBe(false); // replayed at thaw
    expect(playing.paused).toBe(false);
  }
});

it('round-46 #93: source-reset multi-record continuation — hostile removedNodes / target getters on the first record do not abort later records’ reset legs', async () => {
  const p = page();
  const { win, idle, playing } = p;
  // Phase A — hostile removedNodes getter first, good REMOVAL record second.
  {
    win.__truongpaper_set_paused(true);
    await idle.play();
    await playing.play();
    const source = new p.FakeSourceElement();
    source.parentNode = idle;
    const hostile: { target: typeof idle; addedNodes: unknown[] } = { target: idle, addedNodes: [] };
    Object.defineProperty(hostile, 'removedNodes', {
      configurable: true,
      enumerable: true,
      get() { throw new Error('removedNodes exploded46'); },
    });
    const good = { target: idle, addedNodes: [], removedNodes: [source] };
    expect(() => p.mutationObservers[0].cb([hostile, good] as never)).not.toThrow();
    win.__truongpaper_set_paused(false);
    // The good record's removal reset leg ran despite the hostile first
    // record: idle's deferred play was discarded; the control replays.
    expect(idle.paused).toBe(true);
    expect(playing.paused).toBe(false);
  }
  // Phase B — hostile target getter first, good APPEND record second.
  {
    win.__truongpaper_set_paused(true);
    await idle.play();
    await playing.play();
    const source = new p.FakeSourceElement();
    source.parentNode = idle;
    const hostile: { addedNodes: unknown[]; removedNodes: unknown[] } = { addedNodes: [], removedNodes: [] };
    Object.defineProperty(hostile, 'target', {
      configurable: true,
      enumerable: true,
      get() { throw new Error('target exploded46'); },
    });
    const good = { target: idle, addedNodes: [source], removedNodes: [] };
    expect(() => p.mutationObservers[0].cb([hostile, good] as never)).not.toThrow();
    win.__truongpaper_set_paused(false);
    expect(idle.paused).toBe(true); // append reset leg discarded, hostile target notwithstanding
    expect(playing.paused).toBe(false);
  }
});

it('round-47 #93: UNPAUSED reattach ended-restart — restart intent parked while detached, thaw passes detached, reinsertion while unpaused seeks 0 THEN plays (fake records seek order); no-flag twin stays spent', async () => {
  const p = page();
  const { win, playing } = p;
  const observer = p.mutationObservers[0];
  // Phase A — ended-deferred restart intent, detached through the thaw,
  // reattached while UNPAUSED: the reattach itself performs the restart
  // (seek-to-0 first, then native play) and consumes the flag.
  {
    const el = new p.Media();
    el.tagName = 'VIDEO';
    el.ended = true;
    el.currentTime = 77;
    win.__truongpaper_set_paused(true);
    await playing.play();
    await el.play(); // ended-deferred restart intent
    el.isConnected = false;
    observer.cb([{ target: p.root, addedNodes: [], removedNodes: [el] }] as never); // park detached-resume
    win.__truongpaper_set_paused(false); // thaw passes while detached: nothing plays off-DOM
    expect(el.paused).toBe(true);
    expect(el.currentTime).toBe(77);
    expect(el.playCurrentTimes).toEqual([]); // native play never reached yet
    el.isConnected = true;
    observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never); // reattach UNPAUSED
    expect(el.currentTime).toBe(0); // restarted on reattach…
    expect(el.paused).toBe(false);
    expect(el.playCurrentTimes).toEqual([0]); // …with the seek BEFORE the native play
    expect(playing.paused).toBe(false);
  }
  // Phase B — no-URL twin: deferred play recorded while NOT ended (no
  // restart flag), element ends while detached, reattach while unpaused
  // must stay spent: no seek, no native play.
  {
    const el = new p.Media();
    el.tagName = 'VIDEO';
    el.ended = false;
    el.currentTime = 66;
    win.__truongpaper_set_paused(true);
    await playing.play();
    await el.play(); // deferred intent WITHOUT the restart flag
    el.ended = true;
    el.isConnected = false;
    observer.cb([{ target: p.root, addedNodes: [], removedNodes: [el] }] as never);
    win.__truongpaper_set_paused(false);
    el.isConnected = true;
    observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never);
    expect(el.currentTime).toBe(66); // no restart seek
    expect(el.paused).toBe(true); // spent ended media stays paused
    expect(el.playCurrentTimes).toEqual([]); // native play never called
    expect(playing.paused).toBe(false);
  }
});

it('round-47 #93: wrapped play() throwing `ended` getter with a NATIVELY PLAYING element (paused=false) — pauseMedia still runs (unknown = not-ended, mirroring the restart read), no escape, thaw replays without seek; heal-to-ended twin skips', async () => {
  const p = page();
  const { win, playing } = p;
  const armThrowingEnded = (el: InstanceType<typeof p.Media>) => {
    Object.defineProperty(el, 'ended', {
      configurable: true,
      enumerable: true,
      get() { throw new Error('ended getter exploded47'); },
    });
  };
  // Phase A — heal to NOT ended before thaw: the already-playing element
  // is paused by the wrapped play (pauseMedia leg), intent replayed at
  // thaw with NO seek (throwing read minted no restart flag).
  {
    const el = new p.Media();
    el.tagName = 'VIDEO';
    el.paused = false; // natively playing (autoplay), host about to pause
    el.currentTime = 44;
    armThrowingEnded(el);
    expect(() => el.ended).toThrow(/exploded47/); // precondition
    win.__truongpaper_set_paused(true);
    await playing.play();
    await expect(el.play()).resolves.toBeUndefined(); // no escape into the page
    expect(el.paused).toBe(true); // pauseMedia ran despite the throwing read
    expect(el.playCurrentTimes).toEqual([]); // wrapped-suppressed: native play not called
    delete (el as unknown as Record<string, unknown>).ended;
    el.ended = false;
    win.__truongpaper_set_paused(false);
    expect(el.paused).toBe(false); // replayed at thaw
    expect(el.currentTime).toBe(44); // NO restart seek
    expect(el.playCurrentTimes).toEqual([44]); // native play at the pre-thaw position
    expect(playing.paused).toBe(false);
  }
  // Phase B — heal to ENDED before thaw: no restart flag was minted by
  // the throwing read, so the thaw skips the ended element entirely.
  {
    const el = new p.Media();
    el.tagName = 'VIDEO';
    el.paused = false;
    el.currentTime = 33;
    armThrowingEnded(el);
    win.__truongpaper_set_paused(true);
    await playing.play();
    await expect(el.play()).resolves.toBeUndefined();
    expect(el.paused).toBe(true);
    delete (el as unknown as Record<string, unknown>).ended;
    el.ended = true;
    win.__truongpaper_set_paused(false);
    expect(el.paused).toBe(true); // skipped as spent ended media
    expect(el.currentTime).toBe(33); // no restart seek
    expect(el.playCurrentTimes).toEqual([]);
    expect(playing.paused).toBe(false);
  }
});

it('round-47 #93: prune-DRAIN hostile-record leg — queuedRecords [hostile, good] drained via takeRecords (NOT the observer callback): the good record’s source-reset leg still discards, drain baseline still notes', async () => {
  const p = page();
  const { win, idle, playing } = p;
  // Phase A — hostile addedNodes getter FIRST in the queued batch.
  {
    win.__truongpaper_set_paused(true);
    await idle.play(); // deferred while paused
    await playing.play(); // control
    expect(idle.paused).toBe(true);
    const sourceNode = new p.FakeSourceElement();
    const hostile: { target: typeof idle; removedNodes: unknown[] } = { target: idle, removedNodes: [] };
    Object.defineProperty(hostile, 'addedNodes', {
      configurable: true,
      enumerable: true,
      get() { throw new Error('drain addedNodes exploded47'); },
    });
    const good = { target: idle, addedNodes: [sourceNode], removedNodes: [] };
    const takeBefore = p.mutationObservers[0].takeRecords.mock.calls.length;
    p.mutationObservers[0].queuedRecords.push(hostile as never, good as never);
    // Trigger the PRUNE (via an empty callback): queuedRecords are taken
    // and drained through drainRecords — the observer cb never sees them.
    expect(() => p.mutationObservers[0].cb([])).not.toThrow();
    expect(p.mutationObservers[0].takeRecords.mock.calls.length).toBeGreaterThan(takeBefore);
    expect(p.mutationObservers[0].queuedRecords).toHaveLength(0); // drained, not discarded
    win.__truongpaper_set_paused(false);
    expect(idle.paused).toBe(true); // good record's reset leg discarded despite hostile first
    expect(playing.paused).toBe(false);
  }
  // Phase B — hostile TARGET getter first, good APPEND-reset record second.
  {
    win.__truongpaper_set_paused(true);
    await idle.play();
    await playing.play();
    const source = new p.FakeSourceElement();
    source.parentNode = idle;
    const hostile: { addedNodes: unknown[]; removedNodes: unknown[] } = { addedNodes: [], removedNodes: [] };
    Object.defineProperty(hostile, 'target', {
      configurable: true,
      enumerable: true,
      get() { throw new Error('drain target exploded47'); },
    });
    const good = { target: idle, addedNodes: [source], removedNodes: [] };
    p.mutationObservers[0].queuedRecords.push(hostile as never, good as never);
    expect(() => p.mutationObservers[0].cb([])).not.toThrow();
    expect(p.mutationObservers[0].queuedRecords).toHaveLength(0);
    win.__truongpaper_set_paused(false);
    expect(idle.paused).toBe(true); // drain append leg discarded, hostile target notwithstanding
    expect(playing.paused).toBe(false);
  }
});

it('round-48 #93: ended-restart intent recorded while DETACHED (never-connected): the thaw replays it WITH the restart seek (never-connected media is never pruned) and a later unpaused reattach does not double-restart', async () => {
  const p = page();
  const { win, playing } = p;
  const observer = p.mutationObservers[0];
  const el = new p.Media();
  el.tagName = 'VIDEO';
  el.ended = true;
  el.currentTime = 88;
  el.isConnected = false; // never connected at play time
  win.__truongpaper_set_paused(true);
  await playing.play();
  await el.play(); // ended-deferred restart intent, recorded off-DOM
  expect(el.paused).toBe(true);
  expect(el.playCurrentTimes).toEqual([]);
  // Thaw while still detached: never-connected media keeps its
  // tracking through the prune (the documented pool-media
  // exception), so the thaw itself performs the restart —
  // seek-to-0 first, then the native play.
  win.__truongpaper_set_paused(false);
  expect(el.currentTime).toBe(0);
  expect(el.paused).toBe(false);
  expect(el.playCurrentTimes).toEqual([0]); // seek BEFORE the native play
  // Reinsertion while unpaused: already playing, the restart flag
  // was consumed at the thaw — no second seek, no second play.
  el.isConnected = true;
  observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never);
  expect(el.currentTime).toBe(0);
  expect(el.paused).toBe(false);
  expect(el.playCurrentTimes).toEqual([0]);
  expect(playing.paused).toBe(false);
});

it('round-48 #93: thaw with a THROWING `ended` getter and a recorded restart flag — unknown reads as not-ended: plain replay play() with NO seek, flag consumed', async () => {
  const p = page();
  const { win, playing } = p;
  const el = new p.Media();
  el.tagName = 'VIDEO';
  el.ended = true;
  el.currentTime = 55;
  win.__truongpaper_set_paused(true);
  await playing.play();
  await el.play(); // ended-deferred restart intent (flag recorded)
  Object.defineProperty(el, 'ended', {
    configurable: true,
    enumerable: true,
    get() { throw new Error('thaw ended getter exploded48'); },
  });
  expect(() => el.ended).toThrow(/exploded48/); // precondition
  win.__truongpaper_set_paused(false);
  // Unknown = not-ended at the thaw read: the restart seek is
  // skipped (it keys on a KNOWN ended) but the replay still plays —
  // native play() on a genuinely-ended element restarts in real
  // engines, so no seek is needed to recover playback.
  expect(el.paused).toBe(false);
  expect(el.currentTime).toBe(55); // NO restart seek
  expect(el.playCurrentTimes).toEqual([55]); // plain replay at position
  expect(playing.paused).toBe(false);
});

it('round-48 #93: prune-DRAIN hostile SHAPE legs — (A) up-front takeRecords throws once: the late drain still lands the batch; (B) takeRecords always throws: prune does not escape and the thaw still replays; (C) null + throwing-removedNodes records before a good record: good record still drains/discards', async () => {
  const p = page();
  const { win, idle, playing } = p;
  const observer = p.mutationObservers[0];
  // Phase A — up-front takeRecords() THROWS (once): the up-front
  // batch reads as no records (caught), but the LATE takeRecords()
  // at the drain's end returns the queued batch and drains it
  // through the scan — the source-reset discard still lands.
  {
    win.__truongpaper_set_paused(true);
    await idle.play();
    await playing.play();
    const sourceNode = new p.FakeSourceElement();
    sourceNode.parentNode = idle;
    const good = { target: idle, addedNodes: [sourceNode], removedNodes: [] };
    observer.queuedRecords.push(good as never);
    observer.takeRecords.mockImplementationOnce(() => { throw new Error('takeRecords exploded48a'); });
    expect(() => observer.cb([])).not.toThrow();
    expect(observer.queuedRecords).toHaveLength(0); // late drain consumed it
    win.__truongpaper_set_paused(false);
    expect(idle.paused).toBe(true); // discard landed via the late drain
    expect(playing.paused).toBe(false);
  }
  // Phase B — takeRecords() ALWAYS throws: neither drain can take
  // the batch, but the prune must not escape into the callback and
  // the thaw still replays deferred intent on the surviving paths.
  {
    win.__truongpaper_set_paused(true);
    await idle.play();
    await playing.play();
    observer.takeRecords.mockImplementation(() => { throw new Error('takeRecords exploded48b'); });
    try {
      expect(() => observer.cb([])).not.toThrow();
      win.__truongpaper_set_paused(false);
      expect(playing.paused).toBe(false); // control replayed despite the dead drain
      expect(idle.paused).toBe(false); // source-reset leg never drained: intent replays (degraded, unwedged)
    } finally {
      observer.takeRecords.mockImplementation(() => observer.queuedRecords.splice(0));
      observer.queuedRecords.length = 0;
    }
    // Not wedged: a later healthy prune drains normally again
    // (fresh harness page: the Phase-A/B source nodes still parent
    // to this page's idle element, which would spare the append).
    const p2 = page();
    p2.win.__truongpaper_set_paused(true);
    await p2.idle.play();
    expect(p2.idle.paused).toBe(true);
    const sourceNode2 = new p2.FakeSourceElement();
    sourceNode2.parentNode = p2.idle;
    p2.mutationObservers[0].queuedRecords.push({ target: p2.idle, addedNodes: [sourceNode2], removedNodes: [] } as never);
    expect(() => p2.mutationObservers[0].cb([])).not.toThrow();
    p2.win.__truongpaper_set_paused(false);
    expect(p2.idle.paused).toBe(true); // healthy drain discards again
  }
  // Phase C — null record + throwing-removedNodes record ahead of a
  // good append record: per-record isolation skips both hostiles
  // and the good record's source-reset leg still discards.
  // (Fresh page: the host-pause/thaw cycles above leave this page's
  // idle element with prior intent generations.)
  {
    const p3 = page();
    p3.win.__truongpaper_set_paused(true);
    await p3.idle.play();
    await p3.playing.play();
    const hostile: { target: typeof p3.idle; addedNodes: unknown[] } = { target: p3.idle, addedNodes: [] };
    Object.defineProperty(hostile, 'removedNodes', {
      configurable: true,
      enumerable: true,
      get() { throw new Error('drain removedNodes exploded48c'); },
    });
    const sourceNode = new p3.FakeSourceElement();
    sourceNode.parentNode = p3.idle;
    const good = { target: p3.idle, addedNodes: [sourceNode], removedNodes: [] };
    p3.mutationObservers[0].queuedRecords.push(null as never, hostile as never, good as never);
    expect(() => p3.mutationObservers[0].cb([])).not.toThrow();
    expect(p3.mutationObservers[0].queuedRecords).toHaveLength(0);
    p3.win.__truongpaper_set_paused(false);
    expect(p3.idle.paused).toBe(true);
    expect(p3.playing.paused).toBe(false);
  }
});

// ---------------------------------------------------------------------
// Round-49 #93 legs: pauseMedia/wrapped-play throwing-`paused` element-
// itself semantics (R48 guards), reattach poisoned-capture park
// survival + throw-below-capture re-park (R47), and ended-restart
// flag consumption downstream at all 3 sites (thaw, reattach-ended,
// reattach-nonended).
// ---------------------------------------------------------------------

// A throwing `paused` getter that must still let the FAKE NATIVE
// pause() work: a real native pause() bypasses the JS accessor (it
// drives the internal slot), so the fake's own read is the one frame
// allowed through in 'allow' mode — and the one frame forced to throw
// in 'throw-in-native' mode (a native pause() that throws). Every
// other read throws while armed.
const armPausedGetter49 = (
  el: InstanceType<ReturnType<typeof page>['Media']>,
  mode: 'allow' | 'throw-in-native',
) => {
  let underlying = el.paused;
  let armed = true;
  Object.defineProperty(el, 'paused', {
    configurable: true,
    enumerable: true,
    get() {
      const inNativePause = (new Error().stack ?? '').includes('Media.pause');
      if (armed && (mode === 'allow' ? !inNativePause : inNativePause)) {
        throw new Error('paused getter exploded49');
      }
      return underlying;
    },
    set(v: boolean) { underlying = v; },
  });
  return {
    heal: () => { armed = false; },
    readUnderlying: () => underlying,
  };
};

it('round-49 #93: pauseMedia throwing `paused` ELEMENT-ITSELF leg — the throwing tracked element itself is paused (native pause lands) AND its intent replays at thaw (not merely "siblings continued" as in round-36 #25a)', async () => {
  const p = page();
  const throwing = new p.Media();
  throwing.tagName = 'VIDEO';
  await throwing.play(); // tracked + natively playing
  expect(throwing.paused).toBe(false);
  await p.playing.play(); // control
  const armed = armPausedGetter49(throwing, 'allow');
  expect(() => throwing.paused).toThrow(/exploded49/); // precondition: ordinary reads throw
  expect(() => p.win.__truongpaper_set_paused(true)).not.toThrow();
  armed.heal();
  // pauseMedia proceeded under the unknown=not-paused guard: intent
  // recorded AND the native pause landed on the element ITSELF.
  expect(throwing.paused).toBe(true);
  expect(p.playing.paused).toBe(true); // control
  p.win.__truongpaper_set_paused(false);
  expect(throwing.paused).toBe(false); // replayed from its recorded intent
  expect(p.playing.paused).toBe(false);
});

it('round-49 #93: wrapped play() throwing `paused` TWIN — an already-playing element whose paused getter throws: no escape into the page, pauseMedia still pauses it (unknown = not-paused, R48), thaw replays without a restart seek', async () => {
  const p = page();
  const { win, playing } = p;
  const el = new p.Media();
  el.tagName = 'VIDEO';
  el.paused = false; // natively playing (autoplay), never wrapped-played
  el.currentTime = 44;
  const armed = armPausedGetter49(el, 'allow');
  expect(() => el.paused).toThrow(/exploded49/); // precondition
  win.__truongpaper_set_paused(true);
  await playing.play(); // control
  await expect(el.play()).resolves.toBeUndefined(); // no escape into the page
  armed.heal();
  expect(el.paused).toBe(true); // pauseMedia ran despite the throwing read
  expect(el.playCurrentTimes).toEqual([]); // wrapped-suppressed: native play not called
  win.__truongpaper_set_paused(false);
  expect(el.paused).toBe(false); // replayed at thaw
  expect(el.currentTime).toBe(44); // NO restart seek (throwing read minted no flag)
  expect(el.playCurrentTimes).toEqual([44]);
  expect(playing.paused).toBe(false);
});

it('round-49 #93: reattach POISONED ended/paused capture — parks SURVIVE a capture throw (both parks intact, nothing unparked/played); after heal the same reinsertion reattaches and plays', async () => {
  // Phase A — throwing `ended` at capture.
  {
    const p = page();
    const { win, playing } = p;
    const observer = p.mutationObservers[0];
    const el = new p.Media();
    el.tagName = 'VIDEO';
    el.ended = true;
    el.currentTime = 77;
    win.__truongpaper_set_paused(true);
    await playing.play();
    await el.play(); // ended-deferred restart intent
    el.isConnected = false;
    observer.cb([{ target: p.root, addedNodes: [], removedNodes: [el] }] as never); // park detached-resume
    win.__truongpaper_set_paused(false); // thaw passes while detached: nothing plays off-DOM
    expect(el.paused).toBe(true);
    Object.defineProperty(el, 'ended', {
      configurable: true, enumerable: true,
      get() { throw new Error('reattach ended getter exploded49'); },
    });
    el.isConnected = true;
    observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never); // poisoned reattach attempt
    // Parks intact: no seek, no play, still paused — the intent was
    // NOT consumed by the failed capture.
    expect(el.paused).toBe(true);
    expect(el.currentTime).toBe(77);
    expect(el.playCurrentTimes).toEqual([]);
    delete (el as unknown as Record<string, unknown>).ended;
    el.ended = true; // heal
    observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never); // retry reinsertion
    expect(el.currentTime).toBe(0); // restart survived the poisoned attempt
    expect(el.paused).toBe(false);
    expect(el.playCurrentTimes).toEqual([0]);
    expect(playing.paused).toBe(false);
  }
  // Phase B — throwing `paused` at capture.
  {
    const p = page();
    const { win, playing } = p;
    const observer = p.mutationObservers[0];
    const el = new p.Media();
    el.tagName = 'VIDEO';
    el.currentTime = 66;
    win.__truongpaper_set_paused(true);
    await playing.play();
    await el.play(); // deferred intent (no restart flag: not ended)
    el.isConnected = false;
    observer.cb([{ target: p.root, addedNodes: [], removedNodes: [el] }] as never);
    win.__truongpaper_set_paused(false); // thaw while detached
    Object.defineProperty(el, 'paused', {
      configurable: true, enumerable: true,
      get() { throw new Error('reattach paused getter exploded49'); },
    });
    el.isConnected = true;
    observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never); // poisoned attempt
    expect(el.playCurrentTimes).toEqual([]); // nothing played off the poisoned capture
    expect(el.currentTime).toBe(66);
    Object.defineProperty(el, 'paused', { configurable: true, writable: true, enumerable: true, value: true }); // heal (still suppressed-paused)
    observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never); // retry
    expect(el.paused).toBe(false); // plain replay landed
    expect(el.currentTime).toBe(66); // no restart seek (no flag was recorded)
    expect(el.playCurrentTimes).toEqual([66]);
    expect(playing.paused).toBe(false);
  }
});

it('round-49 #93: reattach THROW-BELOW-CAPTURE re-park — a native pause() throwing inside pauseMedia (below the pre-unpark capture) re-parks the was-playing intent; the next reinsertion restores tracking and pauses for real', async () => {
  const p = page();
  const { win, playing } = p;
  const observer = p.mutationObservers[0];
  win.__truongpaper_set_paused(true);
  await playing.play(); // control
  const el = new p.Media();
  el.tagName = 'VIDEO';
  el.paused = false; // natively playing while host-paused (autoplay pool voice)
  el.isConnected = false;
  observer.cb([{ target: p.root, addedNodes: [], removedNodes: [el] }] as never); // park was-playing
  // The native pause will THROW (only inside the fake pause frame);
  // every earlier read (capture, pauseMedia guard) returns the value.
  const armed = armPausedGetter49(el, 'throw-in-native');
  el.isConnected = true;
  observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never); // reattach attempt: capture OK, pauseMedia's native pause throws
  // The throw landed BELOW the capture/unpark: the catch must re-park
  // the was-playing intent in stead of losing it.
  expect(el.playCurrentTimes).toEqual([]);
  armed.heal();
  expect(el.paused).toBe(false); // the throwing native pause never landed
  // Next reinsertion: the re-parked intent reattaches, pauseMedia now
  // pauses for real, and the recorded intent replays at thaw.
  observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never);
  expect(el.paused).toBe(true); // pauseMedia landed this time (still host-paused)
  win.__truongpaper_set_paused(false);
  expect(el.paused).toBe(false); // replayed at thaw
  expect(playing.paused).toBe(false);
});

it('round-49 #93: ended-restart SPENT-NESS downstream at all 3 consumption sites — after the flag is consumed (thaw / reattach-ended / reattach-nonended), a later detach+reattach ending again must NOT seek again (no double restart)', async () => {
  // Site 1 — THAW consumption (4052): flag recorded, thaw under a
  // throwing `ended` getter plain-replays (unknown = not-ended) and
  // consumes; a later detach (was-playing) + reattach while genuinely
  // ended must stay spent (no seek, no second play).
  {
    const p = page();
    const { win, playing } = p;
    const observer = p.mutationObservers[0];
    const el = new p.Media();
    el.tagName = 'VIDEO';
    el.ended = true;
    el.currentTime = 55;
    win.__truongpaper_set_paused(true);
    await playing.play();
    await el.play(); // ended-deferred restart intent (flag set)
    Object.defineProperty(el, 'ended', {
      configurable: true, enumerable: true,
      get() { throw new Error('thaw ended getter exploded49'); },
    });
    win.__truongpaper_set_paused(false); // thaw: plain replay, no seek, flag consumed
    expect(el.paused).toBe(false);
    expect(el.currentTime).toBe(55);
    expect(el.playCurrentTimes).toEqual([55]);
    delete (el as unknown as Record<string, unknown>).ended;
    el.ended = false; // heal to a normally-playing element
    el.isConnected = false;
    observer.cb([{ target: p.root, addedNodes: [], removedNodes: [el] }] as never); // park was-playing
    el.ended = true; // ends while detached
    el.isConnected = true;
    observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never); // reattach unpaused, genuinely ended
    // SPENT: no second restart seek/play from the consumed flag.
    expect(el.currentTime).toBe(55);
    expect(el.playCurrentTimes).toEqual([55]);
    expect(playing.paused).toBe(false);
  }
  // Site 2 — REATTACH-ENDED consumption: restart intent parked while
  // detached, thaw passes, unpaused reattach seeks+plays and consumes;
  // a later detach+reattach ending again must not seek a second time.
  {
    const p = page();
    const { win, playing } = p;
    const observer = p.mutationObservers[0];
    const el = new p.Media();
    el.tagName = 'VIDEO';
    el.ended = true;
    el.currentTime = 77;
    win.__truongpaper_set_paused(true);
    await playing.play();
    await el.play(); // restart intent
    el.isConnected = false;
    observer.cb([{ target: p.root, addedNodes: [], removedNodes: [el] }] as never); // park resume
    win.__truongpaper_set_paused(false); // thaw while detached
    el.isConnected = true;
    observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never); // unpaused reattach: seek 0 + play, flag consumed
    expect(el.currentTime).toBe(0);
    expect(el.playCurrentTimes).toEqual([0]);
    el.ended = false; // playing normally again
    el.isConnected = false;
    observer.cb([{ target: p.root, addedNodes: [], removedNodes: [el] }] as never); // park was-playing
    el.ended = true;
    el.currentTime = 77; // ended again at a later position
    el.isConnected = true;
    observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never);
    expect(el.currentTime).toBe(77); // SPENT: no second seek
    expect(el.playCurrentTimes).toEqual([0]); // and no second native play
    expect(playing.paused).toBe(false);
  }
  // Site 3 — REATTACH-NONENDED consumption: restart flag recorded, but
  // the element is NOT ended at unpaused reattach (plain replay play()
  // spends the flag); a later detach+reattach ending again must not
  // seek (the flag must not survive to seek a never-ended-deferred play).
  {
    const p = page();
    const { win, playing } = p;
    const observer = p.mutationObservers[0];
    const el = new p.Media();
    el.tagName = 'VIDEO';
    el.ended = true;
    el.currentTime = 66;
    win.__truongpaper_set_paused(true);
    await playing.play();
    await el.play(); // restart intent recorded while ended
    el.isConnected = false;
    observer.cb([{ target: p.root, addedNodes: [], removedNodes: [el] }] as never); // park resume
    win.__truongpaper_set_paused(false); // thaw while detached
    el.ended = false; // healed: NOT ended at reattach
    el.isConnected = true;
    observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never); // plain replay, flag consumed here
    expect(el.paused).toBe(false);
    expect(el.currentTime).toBe(66); // plain replay: no seek
    expect(el.playCurrentTimes).toEqual([66]);
    el.isConnected = false;
    observer.cb([{ target: p.root, addedNodes: [], removedNodes: [el] }] as never); // park was-playing
    el.ended = true; // ends while detached
    el.isConnected = true;
    observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never);
    expect(el.currentTime).toBe(66); // SPENT: leaked flag would seek to 0 here
    expect(el.playCurrentTimes).toEqual([66]);
    expect(playing.paused).toBe(false);
  }
});

// ---------------------------------------------------------------------------
// Round-50 slice 93: throwing-playState sweeps/wraps/creation, AudioContext
// flip-flop poison, sync-throw + thaw-ended off-document volume probes,
// and the rejected-play paused-poisoned cleanup.

it('round-50 #93: pauseAnimations sweep with a throwing-playState animation BETWEEN goods — guarded read treats unknown as running (its pause() still runs, sweep continues to siblings), and the thaw replays it the same way', () => {
  const p = page();
  const { win, animation, reveal } = p;
  let badLevel = 'running';
  let badPause = 0;
  let badPlay = 0;
  const badAnim: Record<string, unknown> = {
    id: 'sweep-throw-50',
    playbackRate: 1,
    pause() { badPause += 1; badLevel = 'paused'; },
    play() { badPlay += 1; badLevel = 'running'; },
  };
  Object.defineProperty(badAnim, 'playState', {
    configurable: true, enumerable: true,
    get() { throw new Error('sweep playState exploded50'); },
    set(v: string) { badLevel = v; },
  });
  const otherAnim = {
    id: 'sweep-other-50',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  const live = p.document.getAnimations() as unknown[];
  live.splice(1, 0, badAnim);
  live.push(otherAnim);
  expect(() => win.__truongpaper_set_paused(true)).not.toThrow();
  expect(animation.playState).toBe('paused');
  expect(badPause).toBe(1); // unknown treated as running: pause still landed
  expect(badLevel).toBe('paused');
  expect(otherAnim.playState).toBe('paused'); // CONTINUED past the hostile entry
  expect(reveal.playState).toBe('running');
  expect(() => win.__truongpaper_set_paused(false)).not.toThrow();
  expect(badPlay).toBe(1);
  expect(badLevel).toBe('running');
  expect(animation.playState).toBe('running');
  expect(otherAnim.playState).toBe('running');
});

it('round-50 #93: play()/reverse() while host-paused with a POISONED playState (FakeAnimation throwing mode) — wrapped calls do not throw, re-pause lands, and reverse keeps its negated rate', () => {
  const p = page();
  const { win } = p;
  type AnimCtor = new (keyframes?: unknown, timeline?: unknown, options?: { id?: string }) => InstanceType<typeof p.FakeAnimation>;
  const Anim = (win as unknown as { Animation: AnimCtor }).Animation;
  win.__truongpaper_set_paused(true);
  const anim = new Anim(undefined, undefined, { id: 'poison-play-50' });
  expect(anim.playState).toBe('paused'); // born-paused via the wrapped ctor
  anim.setThrowingPlayStateForTest(true);
  const pausesBefore = anim.pauseCalls;
  expect(() => anim.play()).not.toThrow();
  expect(anim.playCalls).toBeGreaterThanOrEqual(1);
  expect(anim.pauseCalls).toBe(pausesBefore + 1); // wrap re-paused despite unreadable state
  expect(() => anim.reverse()).not.toThrow();
  expect(anim.reverseCalls).toBe(1);
  expect(anim.pauseCalls).toBe(pausesBefore + 2);
  expect(anim.healPlayStateForTest()).toBe('paused');
  expect(anim.playbackRate).toBe(-1); // reverse negation preserved through the guarded sync
  win.__truongpaper_set_paused(false);
});

it('round-50 #93: FakeAnimation throwing-playState CREATION legs — ctor-form and animate()-form animations born poisoned while host-paused are born-paused by the creation wraps (guarded read, pause lands, no escape), with a normal control', () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_set_paused(true);
  // Through window.Animation — the preload's WRAPPED constructor (the
  // raw fake class would bypass the creation wrap entirely).
  type AnimCtor = new (keyframes?: unknown, timeline?: unknown, options?: { id?: string; throwingPlayState?: boolean }) => InstanceType<typeof p.FakeAnimation>;
  const Anim = (win as unknown as { Animation: AnimCtor }).Animation;
  const ctorAnim = new Anim(undefined, undefined, { id: 'ctor-throw-50', throwingPlayState: true });
  expect(ctorAnim.pauseCalls).toBe(1);
  expect(ctorAnim.healPlayStateForTest()).toBe('paused');
  const element = new p.FakeElement();
  const animateAnim = element.animate(undefined, { id: 'animate-throw-50', throwingPlayState: true }) as InstanceType<typeof p.FakeAnimation>;
  expect(animateAnim.pauseCalls).toBe(1);
  expect(animateAnim.healPlayStateForTest()).toBe('paused');
  const okAnim = element.animate(undefined, { id: 'animate-ok-50' }) as InstanceType<typeof p.FakeAnimation>;
  expect(okAnim.playState).toBe('paused'); // control: unpoisoned creation also born-paused
  win.__truongpaper_set_paused(false);
});

it('round-50 #93: AudioContext flip-flop sibling poison — a context whose state getter alternates running/throwing between reads sits BETWEEN two goods; pause+thaw sweeps continue past it, goods suspend/resume exactly once, and the flip-flop context is suspend-called (unknown reads as running)', async () => {
  const p = page();
  const { win, AudioNode, playing, animation } = p;
  const makeContext = () => {
    const ctx = {
      destination: {},
      state: 'running' as string,
      createGain: vi.fn(() => ({ gain: { value: 1 } })),
      addEventListener: vi.fn(),
      suspend: vi.fn(async () => { ctx.state = 'suspended'; }),
      resume: vi.fn(async () => { ctx.state = 'running'; }),
    };
    new AudioNode(ctx).connect(ctx.destination);
    return ctx;
  };
  win.__truongpaper_set_volume(0.5);
  await playing.play();
  const good1 = makeContext();
  const flip = makeContext();
  const good2 = makeContext();
  let flipReads = 0;
  Object.defineProperty(flip, 'state', {
    configurable: true,
    get() {
      flipReads += 1;
      if (flipReads % 2 === 0) throw new Error('flip state getter exploded50');
      return 'running';
    },
  });
  expect(() => win.__truongpaper_set_paused(true)).not.toThrow();
  expect(good1.suspend).toHaveBeenCalledTimes(1);
  expect(good2.suspend).toHaveBeenCalledTimes(1); // CONTINUED past the flip-flop sibling
  expect(flip.suspend).toHaveBeenCalledTimes(1); // unknown reads as running at the sweep
  expect(playing.paused).toBe(true);
  expect(animation.playState).toBe('paused');
  Object.defineProperty(flip, 'state', { configurable: true, writable: true, value: 'running' });
  expect(() => win.__truongpaper_set_paused(false)).not.toThrow();
  expect(good1.resume).toHaveBeenCalledTimes(1);
  expect(good2.resume).toHaveBeenCalledTimes(1);
  expect(flip.resume).toHaveBeenCalledTimes(1);
});

it('round-50 #93: wrapped play() SYNC-THROW on an off-document element — throw surfaces verbatim, the element leaves activeMedia (volume probe: later set_volume does NOT reach it while the document control syncs), and a healed retry re-tracks it', async () => {
  const p = page();
  const { win, playing } = p;
  const outsider = new p.Media();
  outsider.tagName = 'AUDIO';
  outsider.isConnected = false; // never-connected: document query cannot reach it
  win.__truongpaper_set_volume(0.5);
  outsider.failPlaySync = true;
  expect(() => outsider.play()).toThrow('threw synchronously');
  expect(outsider.paused).toBe(true);
  expect(outsider.outputLevel()).toBeCloseTo(0.5); // synced by trackMedia at the play attempt
  win.__truongpaper_set_volume(0.25);
  expect(outsider.outputLevel()).toBeCloseTo(0.5); // NOT swept: deleted from activeMedia on sync-throw
  expect(playing.outputLevel()).toBeCloseTo(0.25); // document control swept
  outsider.failPlaySync = false;
  await outsider.play();
  expect(outsider.paused).toBe(false);
  win.__truongpaper_set_volume(0.3);
  expect(outsider.outputLevel()).toBeCloseTo(0.3); // re-tracked by the successful play
});

it('round-50 #93: thaw-ended OFF-DOCUMENT volume probe — an element that ends WHILE paused (no restart intent) is skipped at thaw AND deleted from activeMedia, so a later set_volume cannot reach the off-document element (document control still syncs)', async () => {
  const p = page();
  const { win, playing } = p;
  const outsider = new p.Media();
  outsider.tagName = 'AUDIO';
  outsider.isConnected = false;
  win.__truongpaper_set_volume(0.5);
  await outsider.play();
  expect(outsider.paused).toBe(false);
  expect(outsider.outputLevel()).toBeCloseTo(0.5);
  win.__truongpaper_set_paused(true);
  expect(outsider.paused).toBe(true);
  outsider.ended = true; // ends while paused: NO play-while-ended restart intent
  const playsBefore = outsider.playCurrentTimes.length;
  win.__truongpaper_set_paused(false);
  expect(outsider.playCurrentTimes).toHaveLength(playsBefore); // thaw did not replay ended media
  expect(outsider.paused).toBe(true);
  win.__truongpaper_set_volume(0.25);
  expect(outsider.outputLevel()).toBeCloseTo(0.5); // deleted from activeMedia at thaw: unswept
  expect(playing.outputLevel()).toBeCloseTo(0.25);
});

it('round-50 #93: rejected-play PAUSED-POISONED cleanup — the rejection cleanup reads `paused` through a throwing getter: the read is guarded (no escape, rejection still surfaces) and the element STAYS tracked (volume probe syncs it, unlike a clean rejection which deletes it)', async () => {
  const p = page();
  const { win } = p;
  const extra = new p.Media();
  extra.tagName = 'AUDIO';
  win.__truongpaper_set_volume(0.5);
  extra.failPlay = true; // native play() rejects and leaves it paused
  let pausedLevel = true;
  Object.defineProperty(extra, 'paused', {
    configurable: true, enumerable: true,
    get() { throw new Error('paused getter exploded50'); },
    set(v: boolean) { pausedLevel = v; },
  });
  await expect(extra.play()).rejects.toThrow('play() was rejected');
  await Promise.resolve();
  await Promise.resolve();
  win.__truongpaper_set_volume(0.25);
  expect(extra.outputLevel()).toBeCloseTo(0.25); // STILL tracked: guarded cleanup kept it
  Object.defineProperty(extra, 'paused', { configurable: true, writable: true, enumerable: true, value: pausedLevel });
  extra.failPlay = false;
  await extra.play();
  expect(extra.paused).toBe(false); // healed element plays normally
});

// ---------------------------------------------------------------------------
// Round-51 slice 93: host-paused notify timing/throwing hook, stale-budget
// re-stamp spare, post-eval timer-global capture, idle timer-arm throws,
// source removeAttributeNode throws, hostile playbackRate sweep, SMIL
// throwing animationsPaused/getCurrentTime, FakeAttr foreign removal.

it('round-51 #93: host-paused NOTIFY TIMING — pause notifies BEFORE the sweep (hook still sees the media playing and only the initial play count), thaw notifies AFTER replay (hook sees the replayed play count); duplicate toggles and wrong-token toggles never notify', async () => {
  const p = page();
  const { win, playing, animation } = p;
  await playing.play();
  const playsAtStart = playing.playCurrentTimes.length;
  const observed: Array<{ next: boolean; playingPaused: boolean; plays: number; anim: string }> = [];
  (win as unknown as Record<string, unknown>).__truongpaper_host_paused_changed = (next: boolean) => {
    observed.push({ next, playingPaused: playing.paused, plays: playing.playCurrentTimes.length, anim: animation.playState });
  };
  win.__truongpaper_set_paused(true);
  // At the pause notify the sweep has NOT run yet: still playing, no new play.
  expect(observed).toEqual([{ next: true, playingPaused: false, plays: playsAtStart, anim: 'running' }]);
  expect(playing.paused).toBe(true);
  expect(animation.playState).toBe('paused');
  // Duplicate pause: early return, no second notify.
  win.__truongpaper_set_paused(true);
  expect(observed).toHaveLength(1);
  // Wrong token (raw unwrapped control): no toggle, no notify.
  (p.raw.__truongpaper_set_paused as (t: string, p_: boolean) => void)('wrong-token-51', false);
  expect(observed).toHaveLength(1);
  expect(playing.paused).toBe(true);
  win.__truongpaper_set_paused(false);
  // At the thaw notify the replay HAS run: play count advanced past playsAtStart.
  expect(observed).toHaveLength(2);
  expect(observed[1].next).toBe(false);
  expect(observed[1].playingPaused).toBe(false);
  expect(observed[1].plays).toBeGreaterThan(playsAtStart);
  expect(observed[1].anim).toBe('running');
  // The sandbox default recording hook (before overwrite) saw the same
  // [true, false] sequence for the toggles driven through it — here the
  // custom hook replaced it, so the default array stays empty.
  expect(p.hostPausedNotifications).toEqual([]);
});

it('round-51 #93: host-paused THROWING HOOK legs — a throwing notify hook and a throwing hook GETTER never break the pause/thaw sweeps (media still pauses/resumes, toggles never throw), and a healed hook receives the next notify', async () => {
  const p = page();
  const { win, playing } = p;
  await playing.play();
  (win as unknown as Record<string, unknown>).__truongpaper_host_paused_changed = () => { throw new Error('notify hook exploded51'); };
  expect(() => win.__truongpaper_set_paused(true)).not.toThrow();
  expect(playing.paused).toBe(true); // sweep completed despite the throwing hook
  expect(() => win.__truongpaper_set_paused(false)).not.toThrow();
  expect(playing.paused).toBe(false);
  // Throwing GETTER for the hook property itself.
  Object.defineProperty(win, '__truongpaper_host_paused_changed', {
    configurable: true,
    get() { throw new Error('hook getter exploded51'); },
  });
  expect(() => win.__truongpaper_set_paused(true)).not.toThrow();
  expect(playing.paused).toBe(true);
  expect(() => win.__truongpaper_set_paused(false)).not.toThrow();
  expect(playing.paused).toBe(false);
  // Heal: a working hook receives the next toggle again.
  const seen: boolean[] = [];
  Object.defineProperty(win, '__truongpaper_host_paused_changed', {
    configurable: true, writable: true,
    value: (next: boolean) => { seen.push(next); },
  });
  win.__truongpaper_set_paused(true);
  expect(seen).toEqual([true]);
  win.__truongpaper_set_paused(false);
  expect(seen).toEqual([true, false]);
});

it('round-51 #93: stale-budget recordDeferredPlay RE-STAMP spare — a non-play re-stamp (detach/reattach re-recording the SAME pre-append intent, gen advances but playGen does not) does NOT spare a pure <source> append: the append discards the deferred play at thaw; the twin with a real post-append play() IS spared', async () => {
  const p = page();
  const { win, idle, playing } = p;
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  // Baseline drain naming idle (sets lastObserverDrainPlayGen).
  p.mutationObservers[0].cb([{ target: idle, addedNodes: [], removedNodes: [] }]);
  const appended = new p.FakeSourceElement();
  appended.parentNode = idle;
  // Append happens (no play after it), then a detach/reattach cycle
  // re-stamps the deferred intent WITHOUT any wrapped play().
  idle.isConnected = false;
  p.mutationObservers[0].cb([{ target: p.root, addedNodes: [], removedNodes: [idle] }]);
  idle.isConnected = true;
  p.mutationObservers[0].cb([{ target: p.root, addedNodes: [idle], removedNodes: [] }]);
  // The pure-append observer leg for the appended source.
  p.mutationObservers[0].cb([{ target: idle, addedNodes: [appended], removedNodes: [] }]);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // NOT replayed: re-stamp did not spare the append
  expect(playing.paused).toBe(false); // control replayed
  // Twin: a REAL wrapped play() after the append advances playGen past
  // the baseline — the stale budget spares the post-append intent.
  const p2 = page();
  const appended2 = new p2.FakeSourceElement();
  appended2.parentNode = p2.idle;
  (p2.idle as unknown as { children: unknown[] }).children.push(appended2);
  p2.win.__truongpaper_set_paused(true);
  await p2.idle.play();
  await p2.playing.play();
  p2.mutationObservers[0].cb([{ target: p2.idle, addedNodes: [], removedNodes: [] }]);
  await p2.idle.play(); // post-append play (after the append above, before this drain's record)
  p2.mutationObservers[0].cb([{ target: p2.idle, addedNodes: [appended2], removedNodes: [] }]);
  p2.win.__truongpaper_set_paused(false);
  expect(p2.idle.paused).toBe(false); // spared: post-append play replayed
  expect(p2.playing.paused).toBe(false);
});

it('round-51 #93: stage timer globals are CAPTURED at eval — post-eval replacement of window.setTimeout/clearTimeout/setInterval/clearInterval with throwing poisons never reaches the preload\'s freeze/rearm (captured natives cancel and re-arm; the page timer still fires)', async () => {
  const p = page();
  const { win } = p;
  const handler = vi.fn();
  win.setTimeout(handler, 1000);
  expect(p.timerHandles.size).toBe(1); // armed through the captured native
  const poisonSet = vi.fn(() => { throw new Error('post-eval setTimeout poison51'); });
  const poisonClear = vi.fn(() => { throw new Error('post-eval clearTimeout poison51'); });
  (win as unknown as Record<string, unknown>).setTimeout = poisonSet;
  (win as unknown as Record<string, unknown>).clearTimeout = poisonClear;
  (win as unknown as Record<string, unknown>).setInterval = poisonSet;
  (win as unknown as Record<string, unknown>).clearInterval = poisonClear;
  // The replacements really are installed on the page global…
  expect(() => (win.setTimeout as (h: () => void, d: number) => void)(() => {}, 1)).toThrow('post-eval setTimeout poison51');
  poisonSet.mockClear();
  poisonClear.mockClear();
  // …but freeze uses the CAPTURED clear, thaw the CAPTURED set.
  win.__truongpaper_set_paused(true);
  expect(poisonClear).not.toHaveBeenCalled();
  expect(p.timerHandles.size).toBe(0); // native handle cancelled via captured clear
  win.__truongpaper_set_paused(false);
  expect(poisonSet).not.toHaveBeenCalled();
  expect(p.timerHandles.size).toBe(1); // re-armed via captured set
  const [handle] = [...p.timerHandles.keys()];
  p.fireTimerHandle(handle);
  expect(handler).toHaveBeenCalledTimes(1);
});

it('round-51 #93: idle timer-arm THROW legs — with the captured native setTimeout throwing, (A) a frame-armed idle entry with options.timeout still delivers via frame (arm throw guarded, no escape, nothing armed in the timer table); (B) frame-throw + arm-throw leaves the entry queued-but-unlatched and the thaw re-schedules it to delivery', async () => {
  // Leg A
  const p = page(true, { setTimeoutThrows: true });
  const ric = (p.win as unknown as Record<string, unknown>).requestIdleCallback as (cb: (d: { didTimeout: boolean }) => void, o?: unknown) => number;
  const cb = vi.fn();
  expect(() => ric(cb, { timeout: 999 })).not.toThrow();
  expect(cb).not.toHaveBeenCalled();
  expect(p.pendingFrames.size).toBeGreaterThan(0); // frame leg armed
  expect(p.timerHandles.size).toBe(0); // timeout arm threw before registering
  p.frame(100);
  expect(cb).toHaveBeenCalledTimes(1);
  // Leg B
  const p2 = page(true, { setTimeoutThrows: true });
  const ric2 = (p2.win as unknown as Record<string, unknown>).requestIdleCallback as (cb: (d: { didTimeout: boolean }) => void, o?: unknown) => number;
  p2.nativeRequest.mockImplementationOnce(() => { throw new Error('rAF request exploded51'); });
  const cb2 = vi.fn();
  expect(() => ric2(cb2)).not.toThrow();
  expect(cb2).not.toHaveBeenCalled();
  expect(p2.pendingFrames.size).toBe(0); // frame leg threw
  expect(p2.timerHandles.size).toBe(0); // 50ms fallback arm threw too
  // Thaw re-schedules the queued entry (latch was cleared, not stranded).
  p2.win.__truongpaper_set_paused(true);
  p2.win.__truongpaper_set_paused(false);
  expect(p2.pendingFrames.size).toBeGreaterThan(0);
  p2.frame(200);
  expect(cb2).toHaveBeenCalledTimes(1);
});

it('round-51 #93: SOURCE removeAttributeNode THROW legs — a detached/foreign node removal throws natively and the parent media deferred play is PRESERVED (presence probe + clear-after-success); a successful in-use removal still clears the parent intent', async () => {
  const p = page();
  const { win, idle, playing } = p;
  const source = new p.FakeSourceElement();
  source.parentNode = idle;
  // Detached: plain-object node never associated with the source.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  expect(() => source.removeAttributeNode({ name: 'src', value: 'detached51.mp4' })).toThrow(/not associated/);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // PRESERVED: native throw preceded any clear
  expect(playing.paused).toBe(false);
  // In-use: attach first (unpaused), then a successful removal clears.
  const node = { name: 'src', value: 'inuse51.mp4' };
  source.setAttributeNode(node);
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  expect(source.removeAttributeNode(node)).toBe(node);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // cleared by the successful removal
  expect(playing.paused).toBe(false);
});

it('round-51 #93: hostile playbackRate sweep — a media element whose captured rate setter throws (rateLevel trap) sits BETWEEN two good media, and an animation whose playbackRate getter throws sits between good animations: the adjustments rate sweep skips only the hostile entries (their levels untouched) and syncs every good sibling after them', async () => {
  const p = page();
  const { win, playing, animation } = p;
  const hostile = new p.Media();
  hostile.tagName = 'AUDIO';
  await hostile.play();
  let hostileLevel = 1;
  Object.defineProperty(hostile, 'rateLevel', {
    configurable: true, enumerable: true,
    get() { return hostileLevel; },
    set() { throw new Error('hostile rateLevel setter exploded51'); },
  });
  const goodAfter = new p.Media();
  goodAfter.tagName = 'AUDIO';
  await goodAfter.play();
  let badAnimLevel = 1;
  const badAnim: Record<string, unknown> = {
    id: 'rate-hostile-51', playState: 'running',
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  Object.defineProperty(badAnim, 'playbackRate', {
    configurable: true, enumerable: true,
    get() { throw new Error('bad anim playbackRate exploded51'); },
    set(v: number) { badAnimLevel = v; },
  });
  const goodAnim = {
    id: 'rate-good-51', playState: 'running', playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  const live = p.document.getAnimations() as unknown[];
  live.splice(1, 0, badAnim);
  live.push(goodAnim);
  win.__truongpaper_set_volume(0.5);
  expect(() => win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 })).not.toThrow();
  expect(playing.playbackRate).toBe(2); // good before the hostile media
  expect(hostileLevel).toBe(1); // hostile setter threw: level untouched, swallowed
  expect(goodAfter.playbackRate).toBe(2); // CONTINUED past the hostile media
  expect(animation.playbackRate).toBe(2); // good animation before the hostile one
  expect(badAnimLevel).toBe(1); // hostile getter threw on the sign read: setter never reached
  expect(goodAnim.playbackRate).toBe(2); // CONTINUED past the hostile animation
});

it('round-51 #93: SMIL throwing animationsPaused/getCurrentTime legs — (A) animationsPaused throws on the first sweep: unknown reads as not-paused, the pause is still attempted and recorded and siblings continue; (B) getCurrentTime throws: record falls back to 0 and the thaw seeks there; (C) animationsPaused throws on a LATER sweep for an already-recorded timeline: unknown reads as still-paused (record untouched, NO re-pause) and the thaw resumes from the live clock', async () => {
  // Leg A
  {
    const p = page();
    const good1 = p.makeSvg(1);
    const bad = p.makeSvg(3.25);
    const good2 = p.makeSvg(2);
    p.documentSvgs.push(good1, bad, good2);
    (bad as unknown as Record<string, unknown>).animationsPaused = () => { throw new Error('animationsPaused exploded51'); };
    expect(() => p.win.__truongpaper_set_paused(true)).not.toThrow();
    expect(good1.pauseCalls).toBe(1);
    expect(bad.pauseCalls).toBe(1); // attempted despite the unreadable state
    expect(good2.pauseCalls).toBe(1); // CONTINUED past the hostile svg
    expect(() => p.win.__truongpaper_set_paused(false)).not.toThrow();
    expect(bad.setTimeCalls).toEqual([3.25]);
    expect(bad.unpauseCalls).toBe(1);
    expect(good1.unpauseCalls).toBe(1);
    expect(good2.unpauseCalls).toBe(1);
  }
  // Leg B
  {
    const p = page();
    const bad = p.makeSvg(7);
    p.documentSvgs.push(bad);
    (bad as unknown as Record<string, unknown>).getCurrentTime = () => { throw new Error('getCurrentTime exploded51'); };
    expect(() => p.win.__truongpaper_set_paused(true)).not.toThrow();
    expect(bad.pauseCalls).toBe(1); // pause landed; recorded time fell back to 0
    expect(() => p.win.__truongpaper_set_paused(false)).not.toThrow();
    expect(bad.setTimeCalls).toEqual([0]); // thaw sought to the guarded 0 fallback
    expect(bad.unpauseCalls).toBe(1);
    delete (bad as unknown as Record<string, unknown>).getCurrentTime;
    expect(bad.getCurrentTime()).toBe(0);
    expect(bad.animationsPaused()).toBe(false);
  }
  // Leg C
  {
    const p = page();
    const svg = p.makeSvg(2.5);
    p.documentSvgs.push(svg);
    p.win.__truongpaper_set_paused(true);
    expect(svg.pauseCalls).toBe(1);
    const slots = svg as unknown as Record<string, unknown>;
    slots.pausedLevel = false; // escaped running (wrap-invisible path)
    slots.timeLevel = 4.25;
    slots.animationsPaused = () => { throw new Error('animationsPaused exploded51-C'); };
    // Later sweep while host-paused: recorded branch reads unknown as
    // still-paused — record untouched, NO re-pause of the escapee.
    p.mutationObservers[0].cb([{ target: p.root, addedNodes: [] }]);
    expect(svg.pauseCalls).toBe(1);
    p.win.__truongpaper_set_paused(false);
    expect(svg.setTimeCalls).toEqual([4.25]); // live clock authoritative at thaw
    expect(svg.unpauseCalls).toBe(1);
    delete slots.animationsPaused;
    expect(svg.animationsPaused()).toBe(false);
  }
});

it('round-51 #93: FakeAttr namespaceURI/localName foreign removal — a foreign-namespace src Attr attached via setAttributeNodeNS reads namespaceURI/localName back, its removeAttributeNode succeeds by identity (probe hits on (ns, local), native detaches without touching the null-ns store) and clears the deferred play; a DETACHED foreign node throws and preserves it', async () => {
  const p = page();
  const { win, idle, playing } = p;
  const foreign = new p.FakeAttr('src', 'foreign51.mp4', 'urn:foreign51');
  expect(foreign.namespaceURI).toBe('urn:foreign51');
  expect(foreign.localName).toBe('src');
  const prefixed = new p.FakeAttr('xlink:src', 'v51', 'urn:xlink51');
  expect(prefixed.localName).toBe('src');
  expect(prefixed.prefix).toBe('xlink');
  expect(prefixed.namespaceURI).toBe('urn:xlink51');
  idle.setAttributeNodeNS('urn:foreign51', foreign);
  expect(foreign.ownerElement).toBe(idle);
  expect(idle.getAttributeNodeNS('urn:foreign51', 'src')).toBe(foreign);
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  expect(idle.removeAttributeNode(foreign)).toBe(foreign);
  expect(foreign.ownerElement).toBeNull();
  expect(idle.getAttributeNodeNS('urn:foreign51', 'src')).toBeNull();
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // cleared: probe hit + native succeeded
  expect(playing.paused).toBe(false);
  // Detached foreign twin: throws natively, deferred play preserved.
  const detached = new p.FakeAttr('src', 'detached51.mp4', 'urn:foreign51');
  win.__truongpaper_set_paused(true);
  await idle.play();
  expect(() => idle.removeAttributeNode(detached)).toThrow(/not associated/);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // preserved
});


it('round-52 #93: FakeAttr PREFIXED attached/removed — a prefixed xlink:src Attr attached via NS: its value write clears the deferred play by LOCAL name, its identity removal clears, and after removal a value write on the detached node clears nothing', async () => {
  const p = page();
  const { win, idle, playing } = p;
  const prefixed = new p.FakeAttr('xlink:src', 'prefixed52.mp4', 'urn:xlink52');
  expect(prefixed.localName).toBe('src');
  expect(prefixed.prefix).toBe('xlink');
  expect(prefixed.namespaceURI).toBe('urn:xlink52');
  expect(prefixed.name).toBe('xlink:src');
  idle.setAttributeNodeNS('urn:xlink52', prefixed);
  expect(prefixed.ownerElement).toBe(idle);
  expect(idle.getAttributeNodeNS('urn:xlink52', 'src')).toBe(prefixed);
  // Attached value write while host-paused: the Attr value trap keys
  // the LOCAL name ('src') and discards idle's deferred play.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  prefixed.value = 'prefixed52-changed.mp4';
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // cleared by the prefixed attached write
  expect(playing.paused).toBe(false);
  expect(idle.getAttributeNodeNS('urn:xlink52', 'src')).toBe(prefixed);
  // Identity removal of the prefixed node clears a fresh deferred play.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  expect(idle.removeAttributeNode(prefixed)).toBe(prefixed);
  expect(prefixed.ownerElement).toBeNull();
  expect(idle.getAttributeNodeNS('urn:xlink52', 'src')).toBeNull();
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // cleared by the removal
  expect(playing.paused).toBe(false);
  // Detached now: a value write reflects nowhere and clears nothing.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  prefixed.value = 'detached52.mp4';
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // preserved: detached write is inert
  expect(playing.paused).toBe(false);
});

it('round-52 #93: SOURCE foreign-identity legs — a same-name/ns/value TWIN node removal throws and preserves the parent deferred play; removal by the ATTACHED identity succeeds and clears it', async () => {
  const p = page();
  const { win, idle, playing } = p;
  const source = new p.FakeSourceElement();
  source.parentNode = idle;
  const attached = new p.FakeAttr('src', 'foreign-src52.mp4', 'urn:foreign52');
  const twin = new p.FakeAttr('src', 'foreign-src52.mp4', 'urn:foreign52');
  expect(twin).not.toBe(attached);
  expect(twin.name).toBe(attached.name);
  expect(twin.namespaceURI).toBe(attached.namespaceURI);
  expect(twin.value).toBe(attached.value);
  source.setAttributeNodeNS('urn:foreign52', attached);
  expect(attached.ownerElement).toBe(source);
  expect(source.getAttributeNodeNS('urn:foreign52', 'src')).toBe(attached);
  // Foreign twin removal: identity mismatch throws natively; the
  // parent media's deferred play is PRESERVED (clear-after-success).
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  expect(() => source.removeAttributeNode(twin)).toThrow(/not associated/);
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // preserved
  expect(playing.paused).toBe(false);
  expect(attached.ownerElement).toBe(source); // twin removal detached nothing
  // Attached identity removal: succeeds and clears the parent intent.
  win.__truongpaper_set_paused(true);
  await idle.play();
  await playing.play();
  expect(source.removeAttributeNode(attached)).toBe(attached);
  expect(attached.ownerElement).toBeNull();
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(true); // cleared by the identity removal
  expect(playing.paused).toBe(false);
});

it('round-52 #93 (round-54 semantics): SMIL rate!=1 throwing animationsPaused — the rate stepper SKIPS that svg this frame (catch-false filter): the hostile timeline never steps while the good sibling does', () => {
  const p = page();
  const bad = p.makeSvg(3.25);
  const good = p.makeSvg(2);
  p.documentSvgs.push(bad, good);
  (bad as unknown as Record<string, unknown>).animationsPaused = () => { throw new Error('animationsPaused exploded52'); };
  // Rate != 1 arms the SMIL rate stepper (rate 1 never frames SMIL).
  p.win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  p.frame(1000); // first frame only seeds the stepper clock
  expect(bad.setTimeCalls).toEqual([]);
  expect(good.setTimeCalls).toEqual([]);
  p.frame(1500); // dt 500ms at rate 2: +0.5s of timeline each
  expect(bad.setTimeCalls).toEqual([]); // skipped: possibly-paused timeline never stepped
  expect(good.setTimeCalls).toEqual([2.5]);
  p.frame(2000);
  expect(bad.setTimeCalls).toEqual([]); // still skipped every frame
  expect(good.setTimeCalls).toEqual([2.5, 3]);
});

it('round-52 #93: readable-running play() SKIP control — an animation recorded running at pause whose playState reads readable "running" at thaw skips the resume play(); the readable-"paused" control replays exactly once', async () => {
  // The plain-object animation fixture has no playCalls counter, so
  // count play() invocations with a wrapper installed after the pause
  // (the thaw's own loop is what must call or skip it).
  const countPlays = (animation: { playState: string; play: () => void }) => {
    let calls = 0;
    const orig = animation.play.bind(animation);
    animation.play = () => { calls += 1; orig(); };
    return () => calls;
  };
  // Control: readable paused at thaw → play() exactly once.
  {
    const p = page();
    const { win, animation } = p;
    win.__truongpaper_set_paused(true);
    expect(animation.playState).toBe('paused');
    const plays = countPlays(animation as never);
    win.__truongpaper_set_paused(false);
    expect(plays()).toBe(1);
    expect(animation.playState).toBe('running');
  }
  // Readable running at thaw (the page escaped the host pause through
  // an unwrapped path): the thaw must SKIP play() — only a readable
  // non-paused state skips, and the entry is still dropped.
  {
    const p = page();
    const { win, animation } = p;
    win.__truongpaper_set_paused(true);
    expect(animation.playState).toBe('paused');
    animation.playState = 'running'; // escaped running, readable
    const plays = countPlays(animation as never);
    win.__truongpaper_set_paused(false);
    expect(plays()).toBe(0); // skipped: already running (readable)
    expect(animation.playState).toBe('running');
  }
});

it('round-53 #93: isActivelyPlaying SPLIT legs — a throwing ended getter does not poison a readable paused=false (was-playing park reached by detached volume/pause sweeps), a throwing paused getter does not poison a readable ended=false; readable ended=true / paused=true controls do NOT park (detached sweeps cannot reach them)', async () => {
  // Stray (document-query-unreachable) media, removed while playing: only
  // a was-playing PARK keeps the detached volume/pause sweeps reaching it.
  const straySetup = async () => {
    const p = page();
    const observer = p.mutationObservers[0];
    const stray = new p.Media();
    stray.tagName = 'AUDIO';
    p.win.__truongpaper_set_volume(0.5);
    await stray.play();
    expect(stray.paused).toBe(false);
    expect(stray.outputLevel()).toBeCloseTo(0.5);
    const remove = () => {
      stray.isConnected = false;
      observer.cb([{ target: p.root, removedNodes: [stray], addedNodes: [] }] as never);
    };
    return { p, win: p.win, stray, remove };
  };
  // Phase A — ended THROWS, paused readable false: unknown ended reads
  // not-ended, so the removal parks was-playing.
  {
    const s = await straySetup();
    let endedLevel = false;
    Object.defineProperty(s.stray, 'ended', {
      configurable: true, enumerable: true,
      get() { throw new Error('ended getter exploded53'); },
      set(v: boolean) { endedLevel = v; },
    });
    s.remove();
    Object.defineProperty(s.stray, 'ended', { configurable: true, writable: true, enumerable: true, value: endedLevel });
    s.win.__truongpaper_set_volume(0.375);
    expect(s.stray.outputLevel()).toBeCloseTo(0.375); // parked: detached volume sweep reaches it
    s.win.__truongpaper_set_paused(true);
    expect(s.stray.paused).toBe(true); // parked: detached pause sweep reaches it
  }
  // Phase B — paused THROWS, ended readable false: unknown paused reads
  // not-paused, so the removal still parks was-playing.
  {
    const s = await straySetup();
    let pausedLevel = false;
    Object.defineProperty(s.stray, 'paused', {
      configurable: true, enumerable: true,
      get() { throw new Error('paused getter exploded53'); },
      set(v: boolean) { pausedLevel = v; },
    });
    s.remove();
    Object.defineProperty(s.stray, 'paused', { configurable: true, writable: true, enumerable: true, value: pausedLevel });
    s.win.__truongpaper_set_volume(0.375);
    expect(s.stray.outputLevel()).toBeCloseTo(0.375); // parked despite the throwing paused read
    s.win.__truongpaper_set_paused(true);
    expect(s.stray.paused).toBe(true);
  }
  // Phase C — readable ended=true, paused=false: NOT actively playing, so
  // no park; detached sweeps cannot reach it after healing.
  {
    const s = await straySetup();
    s.stray.ended = true;
    s.remove();
    s.stray.ended = false; // heal
    s.win.__truongpaper_set_volume(0.375);
    expect(s.stray.outputLevel()).toBeCloseTo(0.5); // NOT parked: volume sweep misses it
    s.win.__truongpaper_set_paused(true);
    expect(s.stray.paused).toBe(false); // NOT parked: pause sweep misses it
  }
  // Phase D — readable paused=true, ended=false: NOT actively playing, no park.
  {
    const s = await straySetup();
    s.stray.paused = true; // raw page-paused state (no wrapper intent)
    s.remove();
    s.stray.paused = false; // heal to playing
    s.win.__truongpaper_set_volume(0.375);
    expect(s.stray.outputLevel()).toBeCloseTo(0.5); // NOT parked
    s.win.__truongpaper_set_paused(true);
    expect(s.stray.paused).toBe(false); // NOT parked
  }
});

it('round-53 #93: clearDeferredPlay SPLIT legs — paused throws but ended readable true drops activeMedia membership (volume probe), ended throws but paused readable true drops it, and BOTH throwing keeps membership (each unknown reads false)', async () => {
  // Setup: tracked outsider with a PROVEN activeMedia baseline (volume
  // sweep reaches it while unpaused), then a RAW paused=true assignment —
  // no native pause() call, so NO pause event fires and the pause-event
  // listener cannot be the dropper: only clearDeferredPlay's own
  // paused/ended reads (via the src-reset trigger) can drop it. (A host
  // pause would fire that event and drop it before the leg even starts;
  // the fake's native pause() also reads `paused` itself.)
  const outsiderSetup = async () => {
    const p = page();
    const { win, playing } = p;
    const outsider = new p.Media();
    outsider.tagName = 'AUDIO';
    outsider.isConnected = false; // only activeMedia can reach it
    win.__truongpaper_set_volume(0.5);
    await outsider.play();
    expect(outsider.paused).toBe(false);
    expect(outsider.outputLevel()).toBeCloseTo(0.5); // baseline: in activeMedia
    outsider.paused = true; // raw: no pause event, membership intact
    return { p, win, playing, outsider };
  };
  // Phase A — paused THROWS, ended readable true: the ended read alone drops it.
  {
    const { win, playing, outsider } = await outsiderSetup();
    outsider.ended = true;
    let pausedLevel = true;
    Object.defineProperty(outsider, 'paused', {
      configurable: true, enumerable: true,
      get() { throw new Error('paused getter exploded53'); },
      set(v: boolean) { pausedLevel = v; },
    });
    expect(() => { outsider.src = 'reset53.mp4'; }).not.toThrow();
    expect(outsider.src).toBe('reset53.mp4');
    Object.defineProperty(outsider, 'paused', { configurable: true, writable: true, enumerable: true, value: pausedLevel });
    outsider.ended = false; // heal
    win.__truongpaper_set_volume(0.25);
    expect(outsider.outputLevel()).toBeCloseTo(0.5); // dropped from activeMedia by the ended read
    expect(playing.outputLevel()).toBeCloseTo(0.25); // document control still swept
  }
  // Phase B — ended THROWS, paused readable true: the paused read alone drops it.
  {
    const { win, playing, outsider } = await outsiderSetup();
    let endedLevel = false;
    Object.defineProperty(outsider, 'ended', {
      configurable: true, enumerable: true,
      get() { throw new Error('ended getter exploded53'); },
      set(v: boolean) { endedLevel = v; },
    });
    expect(() => { outsider.src = 'reset53.mp4'; }).not.toThrow();
    expect(outsider.src).toBe('reset53.mp4');
    Object.defineProperty(outsider, 'ended', { configurable: true, writable: true, enumerable: true, value: endedLevel });
    win.__truongpaper_set_volume(0.25);
    expect(outsider.outputLevel()).toBeCloseTo(0.5); // dropped from activeMedia by the paused read
    expect(playing.outputLevel()).toBeCloseTo(0.25);
  }
  // Phase C — BOTH getters throw: each unknown reads false, so NEITHER read
  // drops activeMedia membership.
  {
    const { win, playing, outsider } = await outsiderSetup();
    let pausedLevel = true;
    let endedLevel = false;
    Object.defineProperty(outsider, 'paused', {
      configurable: true, enumerable: true,
      get() { throw new Error('paused getter exploded53'); },
      set(v: boolean) { pausedLevel = v; },
    });
    Object.defineProperty(outsider, 'ended', {
      configurable: true, enumerable: true,
      get() { throw new Error('ended getter exploded53'); },
      set(v: boolean) { endedLevel = v; },
    });
    expect(() => { outsider.src = 'reset53e.mp4'; }).not.toThrow();
    expect(outsider.src).toBe('reset53e.mp4');
    Object.defineProperty(outsider, 'paused', { configurable: true, writable: true, enumerable: true, value: pausedLevel });
    Object.defineProperty(outsider, 'ended', { configurable: true, writable: true, enumerable: true, value: endedLevel });
    win.__truongpaper_set_volume(0.25);
    expect(outsider.outputLevel()).toBeCloseTo(0.25); // STILL in activeMedia: no read dropped it
    expect(playing.outputLevel()).toBeCloseTo(0.25);
  }
});

it('round-53 #93: AudioNode connect/disconnect HOSTILE legs — throwing context/mediaElement/resume/destination/state/createGain/gain reads never escape: the native connect/disconnect is always attempted with the caller\'s arguments (master fallthroughs pinned)', async () => {
  const makeContext = () => ({
    destination: {} as unknown,
    state: 'running',
    createGain: vi.fn(() => ({ gain: { value: 1 } })),
    addEventListener: vi.fn(),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  });
  // Phase 1 — node.context getter throws: passthrough native, no master.
  {
    const p = page();
    const { AudioNode } = p;
    const ctx = makeContext();
    const node = new AudioNode(ctx as never);
    Object.defineProperty(node, 'context', { configurable: true, get() { throw new Error('context exploded53'); } });
    const dest = { marker: 'dest53' };
    AudioNode.nativeConnect.mockClear();
    expect(() => node.connect(dest)).not.toThrow();
    expect(node.connect(dest)).toBe(dest);
    expect(AudioNode.nativeConnect.mock.calls).toEqual([[dest], [dest]]);
    expect(ctx.createGain).not.toHaveBeenCalled();
  }
  // Phase 2 — context.destination getter throws: passthrough native.
  {
    const p = page();
    const { AudioNode } = p;
    const ctx = makeContext();
    const realDest = ctx.destination;
    Object.defineProperty(ctx, 'destination', { configurable: true, get() { throw new Error('destination exploded53'); } });
    const node = new AudioNode(ctx as never);
    AudioNode.nativeConnect.mockClear();
    expect(() => node.connect(realDest)).not.toThrow();
    expect(node.connect(realDest)).toBe(realDest);
    expect(AudioNode.nativeConnect.mock.calls).toEqual([[realDest], [realDest]]);
    expect(ctx.createGain).not.toHaveBeenCalled();
  }
  // Phase 3 — context.resume getter throws: capability unknown -> bypass master.
  {
    const p = page();
    const { AudioNode } = p;
    const ctx = makeContext();
    Object.defineProperty(ctx, 'resume', { configurable: true, get() { throw new Error('resume exploded53'); } });
    const node = new AudioNode(ctx as never);
    AudioNode.nativeConnect.mockClear();
    expect(() => node.connect(ctx.destination)).not.toThrow();
    expect(AudioNode.nativeConnect.mock.calls).toEqual([[ctx.destination]]);
    expect(ctx.createGain).not.toHaveBeenCalled();
  }
  // Phase 4 — createGain throws: master build fails -> native direct connect attempted.
  {
    const p = page();
    const { AudioNode } = p;
    const ctx = makeContext();
    ctx.createGain.mockImplementation(() => { throw new Error('createGain exploded53'); });
    const node = new AudioNode(ctx as never);
    AudioNode.nativeConnect.mockClear();
    expect(() => node.connect(ctx.destination)).not.toThrow();
    expect(node.connect(ctx.destination)).toBe(ctx.destination);
    expect(AudioNode.nativeConnect.mock.calls).toEqual([[ctx.destination], [ctx.destination]]);
  }
  // Phase 5 — master.gain access throws: same fallthrough to the direct native connect.
  {
    const p = page();
    const { AudioNode } = p;
    const ctx = makeContext();
    ctx.createGain.mockImplementation(() => ({ get gain() { throw new Error('gain exploded53'); } }) as never);
    const node = new AudioNode(ctx as never);
    AudioNode.nativeConnect.mockClear();
    expect(() => node.connect(ctx.destination)).not.toThrow();
    expect(AudioNode.nativeConnect.mock.calls).toEqual([[ctx.destination]]);
  }
  // Phase 6 — mediaElement getter throws: routing mark skipped, master routing still runs.
  {
    const p = page();
    const { AudioNode } = p;
    const master = { gain: { value: 1 } };
    const ctx = makeContext();
    ctx.createGain.mockImplementation(() => master);
    const node = new AudioNode(ctx as never);
    Object.defineProperty(node, 'mediaElement', { configurable: true, get() { throw new Error('mediaElement exploded53'); } });
    AudioNode.nativeConnect.mockClear();
    expect(() => node.connect(ctx.destination)).not.toThrow();
    expect(node.connect(ctx.destination)).toBe(ctx.destination);
    // First connect builds the master ([dest] master->dest, [master] node->master);
    // the second reuses it ([master] only).
    expect(AudioNode.nativeConnect.mock.calls).toEqual([[ctx.destination], [master], [master]]);
  }
  // Phase 7 — context.state getter throws WHILE PAUSED at a destination connect:
  // unknown state reads running, so the host suspend is still attempted.
  {
    const p = page();
    const { win, AudioNode } = p;
    const master = { gain: { value: 1 } };
    const ctx = makeContext();
    ctx.createGain.mockImplementation(() => master);
    Object.defineProperty(ctx, 'state', { configurable: true, get() { throw new Error('state exploded53'); } });
    win.__truongpaper_set_paused(true);
    const node = new AudioNode(ctx as never);
    AudioNode.nativeConnect.mockClear();
    expect(() => node.connect(ctx.destination)).not.toThrow();
    expect(ctx.suspend).toHaveBeenCalled();
    expect(AudioNode.nativeConnect.mock.calls).toEqual([[ctx.destination], [master]]);
  }
  // Phase 8 — disconnect with a throwing node.context: native disconnect with the
  // caller's original arguments, receiver preserved.
  {
    const p = page();
    const { AudioNode } = p;
    const ctx = makeContext();
    const node = new AudioNode(ctx as never);
    node.connect(ctx.destination); // build the master first
    Object.defineProperty(node, 'context', { configurable: true, get() { throw new Error('context exploded53'); } });
    const port = { marker: 'port53' };
    AudioNode.nativeDisconnect.mockClear();
    AudioNode.disconnectReceivers.length = 0;
    expect(() => node.disconnect(ctx.destination, port)).not.toThrow();
    expect(AudioNode.nativeDisconnect.mock.calls).toEqual([[ctx.destination, port]]);
    expect(AudioNode.disconnectReceivers.at(-1)).toBe(node);
  }
  // Phase 9 — disconnect with a throwing context.destination: passthrough native.
  {
    const p = page();
    const { AudioNode } = p;
    const ctx = makeContext();
    const node = new AudioNode(ctx as never);
    node.connect(ctx.destination); // build the master first
    const realDest = ctx.destination;
    Object.defineProperty(ctx, 'destination', { configurable: true, get() { throw new Error('destination exploded53'); } });
    const port = { marker: 'port53b' };
    AudioNode.nativeDisconnect.mockClear();
    expect(() => node.disconnect(realDest, port)).not.toThrow();
    expect(AudioNode.nativeDisconnect.mock.calls).toEqual([[realDest, port]]);
  }
});

it('round-53 #93: mediaFromEvent HOSTILE composedPath legs — a throwing/non-array/poison-entry path falls back per-entry to the next path media or to event.target, and unresolvable events track nothing without throwing', () => {
  // The raw Media fixture is never in the document query, so a host pause
  // reaching it proves the play listener tracked it via mediaFromEvent.
  const attempt = (makeEvent: (media: InstanceType<ReturnType<typeof page>['Media']>, host: unknown) => unknown) => {
    const p = page();
    const media = new p.Media();
    media.paused = false;
    const handler = (p.documentListeners.get('play') ?? []).at(-1)?.handler as (e: unknown) => void;
    expect(handler).toBeTruthy();
    expect(() => handler(makeEvent(media, p.root))).not.toThrow();
    p.win.__truongpaper_set_paused(true);
    return media.paused;
  };
  // A: composedPath() THROWS, target is the media -> fallback target tracks.
  expect(attempt((media) => ({ target: media, composedPath() { throw new Error('composedPath exploded53'); } }))).toBe(true);
  // B: composedPath returns a NON-ARRAY -> fallback target tracks.
  expect(attempt((media) => ({ target: media, composedPath: () => 'not-a-path' }))).toBe(true);
  // C: path[0] instanceof check THROWS (poison prototype), path[1] is media,
  // target is the host -> the per-entry guard skips only the poison entry.
  {
    const poison = new Proxy({}, { getPrototypeOf() { throw new Error('proto exploded53'); } });
    expect(attempt((media, host) => ({ target: host, composedPath: () => [poison, media] }))).toBe(true);
  }
  // D: path has NO media, target is the media -> fallback target tracks.
  expect(attempt((media, host) => ({ target: media, composedPath: () => [host] }))).toBe(true);
  // E: composedPath PROPERTY getter throws, target is the media -> fallback tracks.
  {
    const ev: Record<string, unknown> = {};
    expect(attempt((media) => {
      Object.defineProperty(ev, 'target', { configurable: true, value: media });
      Object.defineProperty(ev, 'composedPath', { configurable: true, get() { throw new Error('composedPath getter exploded53'); } });
      return ev;
    })).toBe(true);
  }
  // F: no composedPath, target is a NON-media host -> nothing tracked, no throw.
  expect(attempt((_media, host) => ({ target: host }))).toBe(false);
  // G: empty event / null event -> nothing tracked, no throw.
  expect(attempt(() => ({}))).toBe(false);
  {
    const p = page();
    const handler = (p.documentListeners.get('play') ?? []).at(-1)?.handler as (e: unknown) => void;
    expect(() => handler(null)).not.toThrow();
    expect(() => handler(undefined)).not.toThrow();
  }
});

it('round-53 #93: SMIL NaN/Infinity/non-number time legs — a bogus getCurrentTime at pause records the 0 fallback (thaw seeks 0, never NaN) and the rate stepper SKIPS the bogus timeline frame-by-frame while stepping good siblings, resuming it once readable', () => {
  // Phase A — NaN at pause: recorded fallback 0, thaw seeks exactly [0].
  {
    const p = page();
    const bad = p.makeSvg(7);
    p.documentSvgs.push(bad);
    (bad as unknown as Record<string, unknown>).getCurrentTime = () => Number.NaN;
    expect(() => p.win.__truongpaper_set_paused(true)).not.toThrow();
    expect(bad.pauseCalls).toBe(1); // pause still attempted/recorded
    expect(() => p.win.__truongpaper_set_paused(false)).not.toThrow();
    expect(bad.setTimeCalls).toEqual([0]); // finite fallback, never NaN
    expect(bad.setTimeCalls.every((t) => Number.isFinite(t))).toBe(true);
    expect(bad.unpauseCalls).toBe(1);
  }
  // Phase B — Infinity and a non-number string take the same 0 fallback.
  for (const bogus of [Number.POSITIVE_INFINITY, '3.5'] as unknown[]) {
    const p = page();
    const bad = p.makeSvg(5);
    p.documentSvgs.push(bad);
    (bad as unknown as Record<string, unknown>).getCurrentTime = () => bogus;
    p.win.__truongpaper_set_paused(true);
    expect(bad.pauseCalls).toBe(1);
    p.win.__truongpaper_set_paused(false);
    expect(bad.setTimeCalls).toEqual([0]);
    expect(bad.unpauseCalls).toBe(1);
  }
  // Phase C — rate stepper: NaN timeline skipped (no bogus seek), good sibling
  // steps; after healing the read the timeline steps again from its live time.
  {
    const p = page();
    const bad = p.makeSvg(3.25);
    const good = p.makeSvg(2);
    p.documentSvgs.push(bad, good);
    (bad as unknown as Record<string, unknown>).getCurrentTime = () => Number.NaN;
    p.win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
    p.frame(1000); // seed
    p.frame(1500); // dt 500ms at rate 2
    expect(bad.setTimeCalls).toEqual([]); // skipped: NaN never reaches setCurrentTime
    expect(good.setTimeCalls).toEqual([2.5]);
    p.frame(2000);
    expect(bad.setTimeCalls).toEqual([]);
    expect(good.setTimeCalls).toEqual([2.5, 3]);
    delete (bad as unknown as Record<string, unknown>).getCurrentTime; // heal: prototype timeLevel 3.25
    p.frame(2500);
    expect(bad.setTimeCalls).toEqual([3.75]); // stepped again once readable
    expect(bad.setTimeCalls.every((t) => Number.isFinite(t))).toBe(true);
  }
});

it('round-53 #93: NS removeAttributeNode legs — a probe-HIT whose native removal THROWS preserves the deferred play (null-ns and foreign-ns), while a probe-hit whose native removal SUCCEEDS clears it (null-ns and foreign-ns)', async () => {
  // Phase A — null-ns probe hit (rigged getAttributeNodeNS) + native throws:
  // the throw propagates and the deferred play is PRESERVED.
  {
    const p = page();
    const { win, idle, playing } = p;
    win.__truongpaper_set_paused(true);
    await idle.play();
    await playing.play();
    const ghost = new p.FakeAttr('src', 'ghost53.mp4');
    Object.defineProperty(idle, 'getAttributeNodeNS', { configurable: true, value: () => ghost });
    expect(() => idle.removeAttributeNodeNS(null, 'src')).toThrow(/not associated/);
    delete (idle as unknown as Record<string, unknown>).getAttributeNodeNS; // probe heals to the prototype
    win.__truongpaper_set_paused(false);
    expect(idle.paused).toBe(false); // PRESERVED: replayed at thaw
    expect(playing.paused).toBe(false);
  }
  // Phase B — null-ns probe hit + native succeeds: returns the node, clears.
  {
    const p = page();
    const { win, idle, playing } = p;
    const attr = new p.FakeAttr('src', 'ns53.mp4');
    idle.setAttributeNodeNS(null, attr);
    win.__truongpaper_set_paused(true);
    await idle.play();
    await playing.play();
    expect(idle.removeAttributeNodeNS(null, 'src')).toBe(attr);
    expect(idle.getAttributeNodeNS(null, 'src')).toBeNull();
    win.__truongpaper_set_paused(false);
    expect(idle.paused).toBe(true); // CLEARED by the successful removal
    expect(playing.paused).toBe(false);
  }
  // Phase C — foreign-ns probe hit + native succeeds: returns the node, clears.
  {
    const p = page();
    const { win, idle, playing } = p;
    const fattr = new p.FakeAttr('src', 'foreign53.mp4', 'urn:foreign53');
    idle.setAttributeNodeNS('urn:foreign53', fattr);
    win.__truongpaper_set_paused(true);
    await idle.play();
    await playing.play();
    expect(idle.removeAttributeNodeNS('urn:foreign53', 'src')).toBe(fattr);
    expect(idle.getAttributeNodeNS('urn:foreign53', 'src')).toBeNull();
    win.__truongpaper_set_paused(false);
    expect(idle.paused).toBe(true); // CLEARED
    expect(playing.paused).toBe(false);
  }
  // Phase D — foreign-ns probe hit (rigged) + native throws: PRESERVED.
  {
    const p = page();
    const { win, idle, playing } = p;
    win.__truongpaper_set_paused(true);
    await idle.play();
    await playing.play();
    const ghost = new p.FakeAttr('src', 'ghost53f.mp4', 'urn:ghost53');
    Object.defineProperty(idle, 'getAttributeNodeNS', {
      configurable: true,
      value: (ns: string | null, name: string) => (ns === 'urn:ghost53' && name === 'src' ? ghost : null),
    });
    expect(() => idle.removeAttributeNodeNS('urn:ghost53', 'src')).toThrow(/not associated/);
    delete (idle as unknown as Record<string, unknown>).getAttributeNodeNS;
    win.__truongpaper_set_paused(false);
    expect(idle.paused).toBe(false); // PRESERVED
    expect(playing.paused).toBe(false);
  }
});

// Round-54 #93: AudioContext resume-FAILURE retention at thaw — a sync
// throwing resume() and a rejecting resume() RETAIN the host-suspended
// record (the next pause+thaw retries it: the pause sweep only re-adds
// RUNNING contexts, so retention is the only path back), while a
// non-promise return is an immediate success that DROPS the record
// (a later cycle never calls resume again for it).
it('round-54 #93: AudioContext thaw resume-fail retention — throw and reject retain for the next thaw; non-promise return drops the record', async () => {
  type CtxInst = InstanceType<ReturnType<typeof page>['FakeAudioContext']>;
  const legs: Array<{
    label: string;
    resume: (counter: { calls: number }) => unknown;
    retained: boolean;
  }> = [
    {
      label: 'sync-throw',
      retained: true,
      resume: (c) => { c.calls += 1; throw new Error('resume exploded54'); },
    },
    {
      label: 'reject',
      retained: true,
      resume: (c) => { c.calls += 1; return Promise.reject(new Error('resume rejected54')); },
    },
    {
      label: 'non-promise',
      retained: false,
      resume: (c) => { c.calls += 1; return undefined; },
    },
  ];
  for (const leg of legs) {
    const p = page();
    const { win } = p;
    const Ctx = (win as unknown as { AudioContext: new () => CtxInst }).AudioContext;
    win.__truongpaper_set_paused(true);
    const ctx = new Ctx();
    expect(ctx.state, leg.label).toBe('suspended'); // born-paused host suspend
    expect(ctx.suspendCalls, leg.label).toBe(1);
    const counter = { calls: 0 };
    (ctx as unknown as Record<string, unknown>).resume = () => leg.resume(counter);
    win.__truongpaper_set_paused(false); // thaw attempt 1 (hostile resume)
    await Promise.resolve();
    await Promise.resolve();
    expect(counter.calls, leg.label).toBe(1);
    expect(ctx.state, leg.label).toBe('suspended'); // hostile resume never ran the context
    expect(ctx.resumeCalls, leg.label).toBe(0); // native resume untouched so far
    // Heal: drop the own resume override (prototype wrap/native again),
    // then a fresh pause+thaw cycle. The pause sweep re-adds only
    // RUNNING contexts, so a retained record is resumed here while a
    // dropped record (non-promise success) is never called again.
    delete (ctx as unknown as Record<string, unknown>).resume;
    win.__truongpaper_set_paused(true);
    win.__truongpaper_set_paused(false);
    if (leg.retained) {
      expect(ctx.resumeCalls, leg.label).toBe(1); // RETAINED → retried and healed
      expect(ctx.state, leg.label).toBe('running');
    } else {
      expect(ctx.resumeCalls, leg.label).toBe(0); // DROPPED on non-promise success
      expect(ctx.state, leg.label).toBe('suspended');
    }
  }
});

it('round-54 #93: WAAPI pause()-THROW record-first — a native animation pause() that throws keeps its resume record (recorded BEFORE the native call): the sibling still pauses, and the thaw replays the throwing animation', () => {
  const p = page();
  const { win } = p;
  const bad = {
    id: 'bad-pause54',
    playState: 'running' as string,
    playbackRate: 1,
    pauseCalls: 0,
    playCalls: 0,
    pause() { this.pauseCalls += 1; this.playState = 'paused'; },
    play() { this.playCalls += 1; this.playState = 'running'; },
  };
  const good = {
    id: 'good-pause54',
    playState: 'running' as string,
    playbackRate: 1,
    pauseCalls: 0,
    playCalls: 0,
    pause() { this.pauseCalls += 1; this.playState = 'paused'; },
    play() { this.playCalls += 1; this.playState = 'running'; },
  };
  (p.document.getAnimations() as unknown[]).push(bad, good);
  // Native pause that LANDS paused and then throws (partly-paused exotic):
  // record-first is what preserves the resume intent through the throw —
  // the thaw only replays recorded animations whose state reads paused.
  bad.pause = () => {
    bad.pauseCalls += 1;
    bad.playState = 'paused';
    throw new Error('animation pause exploded54');
  };
  expect(() => win.__truongpaper_set_paused(true)).not.toThrow();
  expect(bad.pauseCalls).toBe(1); // native pause attempted (landed, then threw)
  expect(bad.playState).toBe('paused'); // pause landed before the throw
  expect(good.pauseCalls).toBe(1); // sweep CONTINUED past the throwing sibling
  expect(good.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  expect(bad.playCalls).toBe(1); // record-first: replayed at thaw despite the pause throw
  expect(bad.playState).toBe('running');
  expect(good.playCalls).toBe(1);
});

it('round-54 #93: document transitionrun while UNPAUSED at host rate ≠ 1 — the handler rate-syncs collected animations immediately (stale internal slots healed) without pausing anything; the reveal animation stays exempt', () => {
  const { win, fire, idle, animation, reveal } = page();
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2.5 });
  expect(animation.playbackRate).toBe(2.5); // adjustments sweep synced existing animations
  // Make both rates stale with plain field writes (the document fixtures
  // are plain objects — no prototype setter trap can re-sync them):
  animation.playbackRate = 1;
  reveal.playbackRate = 1;
  expect(animation.playbackRate).toBe(1);
  expect(animation.playState).toBe('running'); // page is UNPAUSED
  fire('transitionrun', idle);
  expect(animation.playbackRate).toBe(2.5); // transitionrun handler synced at rate ≠ 1 while unpaused
  expect(animation.playState).toBe('running'); // NOT paused by the handler
  expect(reveal.playbackRate).toBe(1); // reveal exemption preserved
});

it('round-54 #93: WRAPPED play() direct syncRate — play() on an already-playing element (no play event fires) syncs its stale rate directly in the wrap, sign preserved', async () => {
  const p = page();
  const { win, playing } = p;
  await playing.play();
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2.5 });
  expect(playing.playbackRate).toBe(2.5);
  // Stale internal slots (native level writes bypass every setter trap):
  (playing as unknown as { rateLevel: number }).rateLevel = 7;
  expect(playing.playbackRate).toBe(7);
  await playing.play(); // already playing: NO 'play' event — only the wrap's direct syncRate can heal this
  expect(playing.playbackRate).toBe(2.5);
  expect(playing.paused).toBe(false);
  // Reversed sign preserved through the same direct leg:
  (playing as unknown as { rateLevel: number }).rateLevel = -7;
  await playing.play();
  expect(playing.playbackRate).toBe(-2.5);
});

it('round-54 #93: thaw OWN-PROPERTY play rejection cleanup — an own-property play() double rejecting at thaw drops the element from activeMedia (stamp unchanged: a later rate sweep with the document query suppressed cannot reach it), while a deferred play() recorded mid-flight (playGen bump) keeps it tracked', async () => {
  // Leg A — stamp unchanged → DROPPED from activeMedia.
  {
    const p = page();
    const { win, playing } = p;
    await playing.play(); // tracked + playing
    win.__truongpaper_set_paused(true);
    expect(playing.paused).toBe(true);
    let ownCalls = 0;
    (playing as unknown as Record<string, unknown>).play = () => {
      ownCalls += 1;
      return Promise.reject(new Error('own play rejected54'));
    };
    win.__truongpaper_set_paused(false); // thaw replay hits the own-property double
    expect(ownCalls).toBe(1);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    // Probe activeMedia membership via the adjustments rate sweep with the
    // document query suppressed (only the activeMedia leg can reach it):
    (playing as unknown as { rateLevel: number }).rateLevel = 7;
    const realQsa = p.document.querySelectorAll;
    p.document.querySelectorAll = (() => []) as never;
    try {
      win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
    } finally {
      p.document.querySelectorAll = realQsa;
    }
    expect(playing.playbackRate).toBe(7); // DROPPED: the sweep never synced it
  }
  // Leg B — deferred play() recorded while the gated replay is in flight
  // (playGen bump) → KEPT: the stale rejection must not drop the freshly
  // tracked element; the next thaw replays it through the wrap.
  {
    const p = page();
    const { win, idle } = p;
    await idle.play();
    win.__truongpaper_set_paused(true);
    expect(idle.paused).toBe(true);
    let ownCalls = 0;
    let rejectOwn!: (e: unknown) => void;
    const gate = new Promise<unknown>((_resolve, reject) => { rejectOwn = reject; });
    (idle as unknown as Record<string, unknown>).play = () => {
      ownCalls += 1;
      return gate;
    };
    win.__truongpaper_set_paused(false); // thaw replay starts (pending on the gate)
    expect(ownCalls).toBe(1);
    // Mid-flight: re-pause, restore the wrapped play, and record a FRESH
    // deferred play() (bumps playGen + re-tracks the element).
    win.__truongpaper_set_paused(true);
    delete (idle as unknown as Record<string, unknown>).play;
    await idle.play(); // deferred branch while paused: playGen advances
    expect(idle.paused).toBe(true); // deferred, not sounded
    rejectOwn(new Error('stale own play rejected54'));
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    // KEPT: the rate sweep (document query suppressed) still reaches it.
    (idle as unknown as { rateLevel: number }).rateLevel = 7;
    const realQsa = p.document.querySelectorAll;
    p.document.querySelectorAll = (() => []) as never;
    try {
      win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
    } finally {
      p.document.querySelectorAll = realQsa;
    }
    expect(idle.playbackRate).toBe(3); // KEPT in activeMedia despite the stale rejection
    win.__truongpaper_set_paused(false);
    expect(idle.paused).toBe(false); // replayed at the next thaw through the wrap
  }
});

// Round-55 #93 twins (final): resume-fail retention variants (resolving
// promise drops, hostile thenable retains, stale resolve after a
// re-recorded suspend keeps the fresh record), WAAPI pause()-throw that
// never lands, transitionrun with a hostile-rate sibling, deferred
// play() rate-sync timing, and a sync-throwing own play() at thaw.
it('round-55 #93: AudioContext thaw resume retention twins — resolving promise DROPS on settle; hostile thenable (throwing .then) RETAINS; a stale resolve landing after a re-pause re-record (stamp moved) keeps the fresh record for the next thaw', async () => {
  type CtxInst = InstanceType<ReturnType<typeof page>['FakeAudioContext']>;
  // Leg A — resolving promise: dropped once settled, never retried.
  {
    const p = page();
    const { win } = p;
    const Ctx = (win as unknown as { AudioContext: new () => CtxInst }).AudioContext;
    win.__truongpaper_set_paused(true);
    const ctx = new Ctx();
    let calls = 0;
    (ctx as unknown as Record<string, unknown>).resume = () => { calls += 1; return Promise.resolve(); };
    win.__truongpaper_set_paused(false);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    expect(calls).toBe(1);
    delete (ctx as unknown as Record<string, unknown>).resume;
    win.__truongpaper_set_paused(true);
    win.__truongpaper_set_paused(false);
    expect(calls).toBe(1); // dropped on resolve: the next cycle never re-calls the own resume
    expect(ctx.resumeCalls).toBe(0); // native untouched (record gone, nothing to retry)
  }
  // Leg B — hostile thenable whose .then throws: retained for the next thaw.
  {
    const p = page();
    const { win } = p;
    const Ctx = (win as unknown as { AudioContext: new () => CtxInst }).AudioContext;
    win.__truongpaper_set_paused(true);
    const ctx = new Ctx();
    let calls = 0;
    (ctx as unknown as Record<string, unknown>).resume = () => {
      calls += 1;
      return { then() { throw new Error('hostile then55'); } };
    };
    expect(() => win.__truongpaper_set_paused(false)).not.toThrow();
    expect(calls).toBe(1);
    delete (ctx as unknown as Record<string, unknown>).resume;
    win.__truongpaper_set_paused(true);
    win.__truongpaper_set_paused(false);
    expect(ctx.resumeCalls).toBe(1); // retained → retried natively and healed
    expect(ctx.state).toBe('running');
  }
  // Leg C — gated resolve landing AFTER a re-pause re-record: the stale
  // success must not delete the fresh host-suspended record (stamp moved).
  {
    const p = page();
    const { win } = p;
    const Ctx = (win as unknown as { AudioContext: new () => CtxInst }).AudioContext;
    win.__truongpaper_set_paused(true);
    const ctx = new Ctx();
    let resolveResume!: () => void;
    const gate = new Promise<void>((resolve) => { resolveResume = resolve; });
    let calls = 0;
    (ctx as unknown as Record<string, unknown>).resume = () => { calls += 1; return gate; };
    win.__truongpaper_set_paused(false); // thaw replay starts, pending on the gate
    expect(calls).toBe(1);
    // Re-pause, heal the own override, and record a FRESH deferred resume
    // intent through the wrap (re-stamps the suspended record).
    win.__truongpaper_set_paused(true);
    delete (ctx as unknown as Record<string, unknown>).resume;
    await ctx.resume(); // paused branch: joins the host-suspended set (new stamp)
    resolveResume(); // stale success lands now — must NOT drop the fresh record
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    win.__truongpaper_set_paused(false);
    expect(ctx.resumeCalls).toBe(1); // fresh record survived → thaw resumed natively
    expect(ctx.state).toBe('running');
  }
});

it('round-55 #93: WAAPI pause()-THROW that never LANDS (playState stays running) — record-first still preserves the resume intent without a spurious replay play(): the thaw skips the already-running animation and the sibling resumes normally', () => {
  const p = page();
  const { win } = p;
  const bad = {
    id: 'bad-pause55',
    playState: 'running' as string,
    playbackRate: 1,
    pauseCalls: 0,
    playCalls: 0,
    pause() { this.pauseCalls += 1; this.playState = 'paused'; },
    play() { this.playCalls += 1; this.playState = 'running'; },
  };
  const good = {
    id: 'good-pause55',
    playState: 'running' as string,
    playbackRate: 1,
    pauseCalls: 0,
    playCalls: 0,
    pause() { this.pauseCalls += 1; this.playState = 'paused'; },
    play() { this.playCalls += 1; this.playState = 'running'; },
  };
  (p.document.getAnimations() as unknown[]).push(bad, good);
  bad.pause = () => {
    bad.pauseCalls += 1;
    throw new Error('animation pause exploded55'); // throw BEFORE landing paused
  };
  expect(() => win.__truongpaper_set_paused(true)).not.toThrow();
  expect(bad.pauseCalls).toBe(1);
  expect(bad.playState).toBe('running'); // never landed
  expect(good.pauseCalls).toBe(1); // sweep continued past the thrower
  expect(good.playState).toBe('paused');
  win.__truongpaper_set_paused(false);
  expect(bad.playCalls).toBe(0); // already running at thaw: no spurious replay needed
  expect(bad.playState).toBe('running');
  expect(good.playCalls).toBe(1);
  expect(good.playState).toBe('running');
});

it('round-55 #93: document transitionrun with a HOSTILE-rate sibling first — the throwing playbackRate getter is skipped per-animation and the good animation still rate-syncs at host rate ≠ 1 while unpaused', () => {
  const p = page();
  const { win, fire, animation } = p;
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2.5 });
  const hostile: Record<string, unknown> = { id: 'hostile-rate55', playState: 'running' };
  Object.defineProperty(hostile, 'playbackRate', {
    configurable: true,
    get() { throw new Error('playbackRate getter exploded55'); },
    set() { throw new Error('playbackRate setter exploded55'); },
  });
  (p.document.getAnimations() as unknown[]).unshift(hostile);
  animation.playbackRate = 1; // stale
  expect(() => fire('transitionrun', p.idle)).not.toThrow();
  expect(animation.playbackRate).toBe(2.5); // synced despite the hostile sibling ahead of it
  expect(animation.playState).toBe('running');
});

it('round-55 #93: WRAPPED play() while PAUSED defers the rate sync — a deferred play() on a stale-rate element does NOT syncRate during the pause; the thaw replay syncs it', async () => {
  const { win, playing } = page();
  await playing.play();
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2.5 });
  expect(playing.playbackRate).toBe(2.5);
  (playing as unknown as { rateLevel: number }).rateLevel = 7;
  win.__truongpaper_set_paused(true);
  expect(playing.paused).toBe(true);
  await playing.play(); // deferred branch while paused
  expect(playing.paused).toBe(true); // still deferred, not sounded
  expect(playing.playbackRate).toBe(7); // NOT syncRate'd during the pause
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(false);
  expect(playing.playbackRate).toBe(2.5); // thaw replay synced the host rate
});

it('round-55 #93: thaw OWN-PROPERTY play SYNC-THROW cleanup — an own play() that throws synchronously at thaw drops the element via the deferred-clear catch (rate sweep with the document query suppressed cannot reach it) while the animation replay still runs', async () => {
  const p = page();
  const { win, playing, animation } = p;
  await playing.play();
  win.__truongpaper_set_paused(true);
  expect(playing.paused).toBe(true);
  expect(animation.playState).toBe('paused');
  let ownCalls = 0;
  (playing as unknown as Record<string, unknown>).play = () => {
    ownCalls += 1;
    throw new Error('own play exploded55');
  };
  expect(() => win.__truongpaper_set_paused(false)).not.toThrow(); // thaw survives the sync throw
  expect(ownCalls).toBe(1);
  expect(animation.playState).toBe('running'); // replay continued past the throwing media entry
  (playing as unknown as { rateLevel: number }).rateLevel = 7;
  const realQsa = p.document.querySelectorAll;
  p.document.querySelectorAll = (() => []) as never;
  try {
    win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
  } finally {
    p.document.querySelectorAll = realQsa;
  }
  expect(playing.playbackRate).toBe(7); // DROPPED from activeMedia by the sync-throw clear
});

it('round-56 #93: WRAPPED play() stale-REJECTION playGen leg — a native rejection landing AFTER a deferred play() recorded mid-flight (re-pause + page play bumps playGen) must NOT drop the freshly tracked element; the control without the mid-flight record drops on rejection', async () => {
  const p = page();
  const { win } = p;
  const MediaCtor = p.playing.constructor as unknown as new () => typeof p.playing;
  // Control: plain rejection drops from activeMedia (volume probe).
  const control = new MediaCtor();
  win.__truongpaper_set_volume(0.5);
  control.failPlay = true;
  await expect(control.play()).rejects.toThrow('play() was rejected');
  win.__truongpaper_set_volume(0.25);
  expect(control.outputLevel()).toBeCloseTo(0.5); // DROPPED: not synced
  // Kept: rejection lands after a mid-flight deferred record.
  const extra = new MediaCtor();
  win.__truongpaper_set_volume(0.5);
  extra.failPlay = true;
  const first = extra.play(); // native rejects; handler queued as microtask
  win.__truongpaper_set_paused(true); // re-pause SYNCHRONOUSLY (handler not yet run)
  const deferred = extra.play(); // paused branch: playGen bump + re-track
  await expect(deferred).resolves.toBeUndefined();
  await expect(first).rejects.toThrow('play() was rejected');
  await Promise.resolve();
  await Promise.resolve();
  // KEPT: the stale rejection must not drop it — volume sweep still syncs.
  win.__truongpaper_set_volume(0.25);
  expect(extra.outputLevel()).toBeCloseTo(0.25);
  // Heal + thaw: the deferred intent replays through the wrap.
  extra.failPlay = false;
  win.__truongpaper_set_paused(false);
  expect(extra.paused).toBe(false);
});

it('round-56 #93: WRAPPED play() SYNC-THROW playGen leg — a synchronously throwing native play() whose throw happens AFTER a mid-call re-pause + deferred play() re-record (currentTime getter reentry bumps playGen) keeps the element tracked (throw still surfaces to the page); the stamp-unmoved twin drops', async () => {
  const p = page();
  const { win } = p;
  const MediaCtor = p.playing.constructor as unknown as new () => typeof p.playing;
  // Control: sync throw with no mid-flight record drops from activeMedia.
  const control = new MediaCtor();
  win.__truongpaper_set_volume(0.5);
  control.failPlaySync = true;
  expect(() => control.play()).toThrow('threw synchronously');
  win.__truongpaper_set_volume(0.25);
  expect(control.outputLevel()).toBeCloseTo(0.5); // DROPPED
  // Kept: the fake native play reads currentTime FIRST — poison that ONE
  // read to re-pause + record a deferred play (playGen bump) mid-call,
  // then let the native throw proceed.
  const extra = new MediaCtor();
  win.__truongpaper_set_volume(0.5);
  extra.failPlaySync = true;
  let reentered = false;
  Object.defineProperty(extra, 'currentTime', {
    configurable: true, enumerable: true,
    get() {
      if (!reentered) {
        reentered = true;
        win.__truongpaper_set_paused(true);
        void extra.play(); // deferred branch while paused: bumps playGen
      }
      return 0;
    },
    set() { /* thaw seek lands nowhere visible in this leg */ },
  });
  expect(() => extra.play()).toThrow('threw synchronously'); // page still sees the throw
  expect(reentered).toBe(true);
  await Promise.resolve();
  // KEPT: stamp moved during the throwing call, so the catch must not drop it.
  win.__truongpaper_set_volume(0.25);
  expect(extra.outputLevel()).toBeCloseTo(0.25);
  delete (extra as unknown as Record<string, unknown>).currentTime;
  extra.failPlaySync = false;
  win.__truongpaper_set_paused(false);
  expect(extra.paused).toBe(false); // deferred intent survived + replayed at thaw
});

it('round-56 #93: REATTACH rejection/sync-throw legs (ended + plain, own-property play) — the reattach replay calls the element OWN play(); a rejection or sync throw with the playGen stamp unmoved drops the element from activeMedia (rate probe unreachable), the ended branch still seeks to 0 BEFORE the own play call, and no throw escapes the observer callback', async () => {
  const setup = (ended: boolean) => {
    const p = page();
    const { win } = p;
    const observer = p.mutationObservers[0];
    const el = new p.Media();
    el.tagName = 'VIDEO';
    el.ended = ended;
    el.currentTime = 77;
    win.__truongpaper_set_paused(true);
    return { p, win, observer, el };
  };
  // Drive helper with the correct observer target (p.root like the r47 leg).
  const drive = async (ended: boolean, ownPlay: (el: InstanceType<ReturnType<typeof page>['Media']>) => void) => {
    const { p, win, observer, el } = setup(ended);
    await el.play();
    el.isConnected = false;
    observer.cb([{ target: p.root, addedNodes: [], removedNodes: [el] }] as never);
    win.__truongpaper_set_paused(false);
    expect(el.paused).toBe(true);
    expect(el.playCurrentTimes).toEqual([]); // native play never reached the fake yet
    ownPlay(el);
    el.isConnected = true;
    expect(() => observer.cb([{ target: p.root, addedNodes: [el], removedNodes: [] }] as never)).not.toThrow();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    return { p, win, el };
  };
  // Plain + rejection.
  {
    let calls = 0;
    const { p, win, el } = await drive(false, (target) => {
      (target as unknown as Record<string, unknown>).play = () => { calls += 1; return Promise.reject(new Error('reattach plain rejected56')); };
    });
    expect(calls).toBe(1);
    expect(el.paused).toBe(true);
    expect(el.currentTime).toBe(77); // plain branch never seeks
    (el as unknown as { rateLevel: number }).rateLevel = 7;
    win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
    expect(el.playbackRate).toBe(7); // DROPPED
    void p;
  }
  // Plain + sync-throw.
  {
    let calls = 0;
    const { win, el } = await drive(false, (target) => {
      (target as unknown as Record<string, unknown>).play = () => { calls += 1; throw new Error('reattach plain sync56'); };
    });
    expect(calls).toBe(1);
    expect(el.paused).toBe(true);
    (el as unknown as { rateLevel: number }).rateLevel = 7;
    win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
    expect(el.playbackRate).toBe(7); // DROPPED via the catch leg
  }
  // Ended + rejection: seek-to-0 happens BEFORE the own play call.
  {
    const seenAtCall: number[] = [];
    const { win, el } = await drive(true, (target) => {
      (target as unknown as Record<string, unknown>).play = () => { seenAtCall.push(target.currentTime); return Promise.reject(new Error('reattach ended rejected56')); };
    });
    expect(seenAtCall).toEqual([0]); // seek ordered before play
    expect(el.currentTime).toBe(0);
    (el as unknown as { rateLevel: number }).rateLevel = 7;
    win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
    expect(el.playbackRate).toBe(7); // DROPPED
  }
  // Ended + sync-throw: seek still ordered before the throwing own play.
  {
    const seenAtCall: number[] = [];
    const { win, el } = await drive(true, (target) => {
      (target as unknown as Record<string, unknown>).play = () => { seenAtCall.push(target.currentTime); throw new Error('reattach ended sync56'); };
    });
    expect(seenAtCall).toEqual([0]);
    (el as unknown as { rateLevel: number }).rateLevel = 7;
    win.__truongpaper_apply_web_adjustments({ playbackSpeed: 3 });
    expect(el.playbackRate).toBe(7); // DROPPED via the catch leg
  }
});

it('round-56 #93: thaw IN-REPLAY synchronous intent leg — a replay play() that SYNCHRONOUSLY re-pauses and records a fresh deferred intent mid-replay (gen+playGen bump) survives the stamp-checked success removal: the next thaw replays it', async () => {
  const p = page();
  const { win, playing } = p;
  await playing.play();
  win.__truongpaper_set_paused(true);
  expect(playing.paused).toBe(true);
  let ownCalls = 0;
  (playing as unknown as Record<string, unknown>).play = () => {
    ownCalls += 1;
    // Synchronous in-replay intent: re-pause + record a fresh deferred
    // play through the wrap (own removed first so the wrap runs).
    win.__truongpaper_set_paused(true);
    delete (playing as unknown as Record<string, unknown>).play;
    void playing.play();
    return Promise.resolve();
  };
  expect(() => win.__truongpaper_set_paused(false)).not.toThrow();
  expect(ownCalls).toBe(1);
  expect(playing.paused).toBe(true); // the nested pause stands after the outer thaw
  // The fresh intent survived the outer replay's success removal: the
  // next thaw replays it through the (restored) wrap.
  win.__truongpaper_set_paused(false);
  expect(playing.paused).toBe(false);
});

it('round-56 #93: fireTimer STALE-AFTER-REARM leg — a native callback captured from the pre-freeze arm, fired AFTER the thaw re-armed the entry (generation moved, now unpaused), must not run the handler or null the LIVE handle; the live arm still fires exactly once (timeout + interval twins)', () => {
  const p = page();
  const { win } = p;
  // Timeout twin.
  const tick = vi.fn();
  win.setTimeout(tick, 1000);
  const armed = p.latestTimer()!;
  const staleCb = armed[1].cb as () => void;
  win.__truongpaper_set_paused(true);
  expect(p.timerHandles.has(armed[0])).toBe(false); // frozen arm cancelled
  win.__truongpaper_set_paused(false); // thaw REARMS (new generation + handle)
  const rearmed = p.latestTimer()!;
  expect(rearmed[0]).not.toBe(armed[0]);
  staleCb(); // stale generation firing while UNPAUSED
  expect(tick).not.toHaveBeenCalled();
  expect(p.timerHandles.has(rearmed[0])).toBe(true); // live handle NOT nulled by the stale fire
  p.fireTimerHandle(rearmed[0]);
  expect(tick).toHaveBeenCalledTimes(1);
  // Interval twin: stale fire after rearm neither runs the handler nor
  // rearms a duplicate (exactly one live handle afterwards).
  const itick = vi.fn();
  win.setInterval(itick, 50);
  const iArmed = p.latestTimer()!;
  const iStaleCb = iArmed[1].cb as () => void;
  win.__truongpaper_set_paused(true);
  win.__truongpaper_set_paused(false);
  const iRearmed = p.latestTimer()!;
  expect(iRearmed[0]).not.toBe(iArmed[0]);
  iStaleCb();
  expect(itick).not.toHaveBeenCalled();
  expect(p.timerHandles.has(iRearmed[0])).toBe(true);
  expect([...p.timerHandles.keys()].filter((h) => h === iRearmed[0])).toHaveLength(1);
  p.fireTimerHandle(iRearmed[0]);
  expect(itick).toHaveBeenCalledTimes(1);
  expect(p.latestTimer()![0]).not.toBe(iRearmed[0]); // re-armed exactly once by the live fire
});

it('round-56 #93: stage .call(window) receiver legs — timer handlers (timeout + interval) and the idle FALLBACK callback are invoked with `this` === window (the native callback receiver), never undefined/entry', () => {
  const p = page();
  const { win } = p;
  const receivers: unknown[] = [];
  win.setTimeout(function (this: unknown) { receivers.push(this); }, 10);
  p.fireTimerHandle(p.latestTimer()![0]);
  win.setInterval(function (this: unknown) { receivers.push(this); }, 10);
  p.fireTimerHandle(p.latestTimer()![0]);
  expect(receivers).toEqual([win, win]);
  // Idle fallback (no native pair): delivered on a frame with window receiver.
  const p2 = page();
  const ric = (p2.win as unknown as Record<string, unknown>).requestIdleCallback as (cb: (d: unknown) => void, o?: unknown) => number;
  const idleReceivers: unknown[] = [];
  const idleDeadlines: Array<{ didTimeout: boolean }> = [];
  ric(function (this: unknown, deadline: unknown) { idleReceivers.push(this); idleDeadlines.push(deadline as { didTimeout: boolean }); }, { timeout: 30 });
  p2.frame(100);
  expect(idleReceivers).toEqual([p2.win]);
  expect(idleDeadlines).toEqual([{ didTimeout: false, timeStamp: 100, timeRemaining: expect.any(Function) }]);
});
