// src/components/ContextMenu.tsx
// The app's own right-click menu (replaces the web view's Reload / Inspect menu): text editing
// on fields and selections, and quick wallpaper controls everywhere else.
import React, { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { ClipboardPaste, Copy, Pause, Play, Scissors, Settings, SkipForward, TextSelect } from 'lucide-react';
import { useAppStore } from '../store/useAppStore';
import { toast } from '../store/feedback';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import { capturedDrawnItemId, drawnRoutingSnapshotForMonitor, endPlaybackNext, isPlaybackNextPending, refreshLiveLandedForNext, tryBeginPlaybackNext, usePlaybackNextPending, type DrawnRoutingSnapshot } from './SourceDetails';

export interface ContextMenuItem {
  label: string;
  icon: React.ReactNode;
  run: () => void | Promise<void>;
  disabled?: boolean;
}

type Editable = HTMLInputElement | HTMLTextAreaElement;

const TEXT_INPUT_TYPES = new Set(['text', 'search', 'url', 'email', 'tel', 'password', 'number', '']);

/** The text field the click landed in, if any. The `type` read is
 *  guarded (round-53): a foreign input whose type getter throws (or
 *  varies) reads as not-a-text-field instead of escaping the caller. */
export function editableTarget(target: EventTarget | null): Editable | null {
  try {
    if (target instanceof HTMLTextAreaElement) return target;
    if (target instanceof HTMLInputElement && TEXT_INPUT_TYPES.has(target.type)) return target;
  } catch { return null; }
  return null;
}

/** The editing HOST for a contentEditable target (round-52): walk up
 *  from the target (element, or a text node's parent) to the first
 *  `isContentEditable` element, then up to the ancestor-or-self that
 *  actually carries a non-`false` contenteditable attribute (the
 *  host whose contents the selection APIs act on). Null when the
 *  target is not in an editable subtree. Every read is guarded: a
 *  throwing getter reads as "not editable" instead of escaping. */
/** Editable check for one element: the `isContentEditable` IDL
 *  (inherited through ancestors), OR — for engines/fixtures that do
 *  not implement it (jsdom) — a non-`false` `contenteditable`
 *  attribute / `contentEditable` property on the element itself. */
/** Valid contenteditable attribute VALUES only (round-55): the
 *  enumerated attribute's true states are '' (true), 'true' and
 *  'plaintext-only' (ASCII case-insensitive) — any other spelling
 *  ('false', 'yes', a host's arbitrary token) is NOT an editable
 *  claim in the fallback legs below. */
function contentEditableAttrIsValid(attr: unknown): boolean {
  if (typeof attr !== 'string') return false;
  const v = attr.trim().toLowerCase();
  return v === '' || v === 'true' || v === 'plaintext-only';
}
function elementIsContentEditable(el: Element): boolean {
  try { if ((el as HTMLElement).isContentEditable === true) return true; } catch { /* fall through */ }
  try {
    const attr = (el as HTMLElement).getAttribute?.('contenteditable');
    if (attr !== null && attr !== undefined) return contentEditableAttrIsValid(attr);
  } catch { /* fall through */ }
  try {
    const prop: unknown = (el as HTMLElement).contentEditable;
    if (prop === 'true' || prop === '') return true;
  } catch { /* unreadable */ }
  return false;
}
/** Explicit `contenteditable=false` on one element (attribute or the
 *  IDL property): an editable-island boundary — walks STOP here and
 *  read as not-editable instead of continuing to an editable ancestor
 *  beyond it (round-53). Guarded: unreadable reads are not explicit. */
function elementExplicitlyNonEditable(el: Element): boolean {
  try {
    const attr = (el as HTMLElement).getAttribute?.('contenteditable');
    if (typeof attr === 'string' && attr.trim().toLowerCase() === 'false') return true;
  } catch { /* fall through to the property read */ }
  try {
    const prop: unknown = (el as HTMLElement).contentEditable;
    if (prop === 'false') return true;
  } catch { /* unreadable */ }
  return false;
}
function contentEditableHostOf(target: EventTarget | null): HTMLElement | null {
  try {
    let el: Element | null = target instanceof Element
      ? target
      : target instanceof Node ? target.parentElement : null;
    const seen = new Set<Element>();
    while (el && !seen.has(el) && seen.size < 100) {
      seen.add(el);
      // Stop at an explicit non-editable island (round-53): content
      // inside a `contenteditable=false` subtree is NOT editable
      // even when an editable ancestor exists beyond it.
      if (elementExplicitlyNonEditable(el)) return null;
      const editable = elementIsContentEditable(el);
      if (editable) {
        let host: Element | null = el;
        const hostSeen = new Set<Element>();
        while (host && !hostSeen.has(host) && hostSeen.size < 100) {
          hostSeen.add(host);
          let attr: string | null = null;
          try { attr = (host as HTMLElement).getAttribute?.('contenteditable') ?? null; } catch { attr = null; }
          // Stop at an explicit island boundary on the way to the
          // claiming host too (round-53): a false ancestor between
          // the editable element and the host voids the claim.
          if (elementExplicitlyNonEditable(host)) return null;
          if (attr !== null && contentEditableAttrIsValid(attr)) return host as HTMLElement;
          try { host = host.parentElement; } catch { break; }
        }
        return el as HTMLElement;
      }
      try { el = el.parentElement; } catch { break; }
    }
  } catch { /* unreadable target: not editable */ }
  return null;
}

/** Live recheck that a captured field is STILL a text-editable target:
 *  a `type` flip behind the open menu (text → checkbox/radio/range/color/
 *  file/hidden/button/…) must fail every command path — paste would
 *  otherwise corrupt the flipped control through the native-setter +
 *  synthetic-input fallback in insertText, and Select-all would pose as
 *  enabled on a control with no text selection. */
function fieldStillEditable(field: Editable): boolean {
  try {
    if (field instanceof HTMLTextAreaElement) return true;
    return field instanceof HTMLInputElement && TEXT_INPUT_TYPES.has(field.type);
  } catch { return false; }
}

/** Disabled for every field command (round-56, shared): the `disabled`
 *  IDL reflects only the field's OWN attribute, so a field inside a
 *  disabled <fieldset> (past its first legend) read enabled at every
 *  recheck — `:disabled` matching accounts for fieldset disabling.
 *  Guarded like the build-time read: a throwing `matches` falls back to
 *  the IDL read, and an unreadable IDL fails CLOSED (disabled). */
function fieldIsDisabled(field: Editable): boolean {
  try { return field.matches(':disabled'); } catch { /* fall through to the IDL read */ }
  try { return !!field.disabled; } catch { return true; }
}

/** Computed-style hidden test for one element: display:none or
 *  visibility:hidden/collapse. A throwing getComputedStyle (foreign
 *  element) reads as "not hidden by this leg" and falls through. */
function elementComputedHidden(el: Element): boolean {
  try {
    if (typeof getComputedStyle !== 'function') return false;
    const style = getComputedStyle(el);
    return style.display === 'none' || style.visibility === 'hidden' || style.visibility === 'collapse';
  } catch { return false; }
}

/** Inert fields are treated exactly like disabled ones: an inert subtree
 *  behind the menu must not allow Copy/Cut/Paste/Select-all (focus() no-ops
 *  there, but the setRangeText/native-setter fallbacks would still mutate
 *  the hidden field). The property, an attribute on the field itself, or
 *  any inert ancestor (closest covers self) all count. */
function fieldIsInert(field: Editable): boolean {
  try { if ((field as HTMLElement).inert) return true; } catch { /* fall through */ }
  try { if (field.closest?.('[inert]')) return true; } catch { /* fall through to the hidden legs */ }
  // Hidden fields are inert-equivalent too: a display:none (self or
  // ancestor) or visibility:hidden field behind the open menu must not
  // allow Copy/Cut/Paste/Select-all (its computed visibility already
  // accounts for a visible override; display:none has no override, so
  // ancestors count for it — and for visibility unless the field itself
  // computes to an explicit `visible` override).
  if (elementComputedHidden(field)) return true;
  let fieldVisibility = '';
  try { fieldVisibility = typeof getComputedStyle === 'function' ? getComputedStyle(field).visibility : ''; } catch { fieldVisibility = ''; }
  let ancestor: Element | null = null;
  try { ancestor = field.parentElement; } catch { ancestor = null; }
  for (let hops = 0; ancestor && hops < 100; hops += 1) {
    try {
      if (typeof getComputedStyle === 'function') {
        const ancestorStyle = getComputedStyle(ancestor);
        if (ancestorStyle.display === 'none') return true;
        if (fieldVisibility !== 'visible'
          && (ancestorStyle.visibility === 'hidden' || ancestorStyle.visibility === 'collapse')) return true;
      }
    } catch { /* unreadable ancestor: keep walking */ }
    try { ancestor = ancestor.parentElement; } catch { break; }
  }
  // offsetParent null-ish leg, corroborated by computed style: in a real
  // layout a non-fixed element with no offsetParent is not rendered. A
  // fixed-position element legitimately nulls offsetParent while visible,
  // and a no-layout environment (offsetParent always null, body rects
  // empty) must not inert every field — so this leg requires a
  // layout-capable document (or an explicitly own null offsetParent, as
  // layout mocks install) AND a non-fixed computed position.
  try {
    const offsetParent: unknown = (field as HTMLElement).offsetParent;
    if (offsetParent === null) {
      let position = '';
      try { position = typeof getComputedStyle === 'function' ? getComputedStyle(field).position : ''; } catch { position = ''; }
      if (position === 'fixed') return false;
      let layoutCapable = false;
      try { layoutCapable = !!document.body?.getClientRects?.().length; } catch { layoutCapable = false; }
      let ownNullOffsetParent = false;
      try { ownNullOffsetParent = Object.hasOwn(field, 'offsetParent'); } catch { ownNullOffsetParent = false; }
      if (layoutCapable || ownNullOffsetParent) return true;
    }
  } catch { /* offsetParent unreadable: the computed-style legs above stand */ }
  return false;
}

/** Selection snapshot for focus() preservation (round-50): focusing a
 *  field can collapse/move its caret (WKWebView mouse-opened menus
 *  focus on activation), which would silently change what Copy/Cut/
 *  Paste act on. Capture value + selection triple BEFORE focus() and
 *  restore it after — only when the field still holds the SAME value
 *  (a focus handler that rewrote the value owns the new caret) and
 *  the range still fits it. Every read is guarded: types without a
 *  selection API (number inputs throw/null) snapshot nulls and skip
 *  the restore. */
interface FieldSelectionSnapshot { value: string; start: number | null; end: number | null; direction: 'forward' | 'backward' | 'none' | null }
function captureFieldSelection(field: unknown): FieldSelectionSnapshot | null {
  try {
    if (!(field instanceof HTMLInputElement) && !(field instanceof HTMLTextAreaElement)) return null;
    let value: string;
    try { value = field.value; } catch { return null; }
    let start: number | null = null;
    let end: number | null = null;
    let direction: FieldSelectionSnapshot['direction'] = null;
    try { start = field.selectionStart; } catch { start = null; }
    try { end = field.selectionEnd; } catch { end = null; }
    try {
      const d: unknown = field.selectionDirection;
      if (d === 'forward' || d === 'backward' || d === 'none') direction = d;
    } catch { direction = null; }
    return { value, start, end, direction };
  } catch { return null; }
}
function restoreFieldSelection(field: unknown, snap: FieldSelectionSnapshot | null): void {
  if (!snap || snap.start === null || snap.end === null) return;
  try {
    if (!(field instanceof HTMLInputElement) && !(field instanceof HTMLTextAreaElement)) return;
    // Same-value gate: a value changed since capture (focus handler or
    // the activation itself) owns a fresh caret context — restoring
    // the stale range would resurrect a superseded selection.
    if (field.value !== snap.value) return;
    const start = Math.min(Math.max(0, snap.start), snap.value.length);
    const end = Math.min(Math.max(0, snap.end), snap.value.length);
    if (typeof field.setSelectionRange === 'function') {
      if (snap.direction) field.setSelectionRange(start, end, snap.direction);
      else field.setSelectionRange(start, end);
    }
  } catch { /* selection API unavailable: focus alone stands */ }
}

/** Focus `field` and report whether focus actually LANDED on it
 *  (activeElement === field): a hidden/inert/disabled field's focus()
 *  no-ops (or throws on foreign mocks), and the execCommand /
 *  setRangeText / native-setter paths below must never run against
 *  whatever unrelated element happens to hold focus instead. The
 *  pre-focus selection is restored after landing (round-50, see
 *  captureFieldSelection) so the command acts on the user's range. */
function focusField(field: Editable): boolean {
  const beforeFocus = captureFieldSelection(field);
  try { field.focus(); } catch { return false; }
  let landed = false;
  try { landed = document.activeElement === field; } catch { landed = false; }
  if (!landed) return false;
  restoreFieldSelection(field, beforeFocus);
  try { return document.activeElement === field; } catch { return false; }
}

function focusLanded(field: Editable): boolean {
  try { return document.activeElement === field; } catch { return false; }
}

function hasSelection(field: Editable): boolean {
  try {
    return (field.selectionStart ?? 0) !== (field.selectionEnd ?? 0);
  } catch {
    return false; // number inputs have no selection API
  }
}

/** Input types with NO text-selection API in Chromium: `select()` is a
 *  no-op (and selectionStart/setSelectionRange throw or read null) for
 *  number and the date/time family. Email DOES support selection in
 *  Chromium, so it stays supported. Textareas always support it. This
 *  mirrors the type table `hasSelection` relies on (its try/catch is the
 *  runtime backstop); Select-all gates on it up front instead of looking
 *  enabled and silently doing nothing. */
const NO_SELECTION_INPUT_TYPES = new Set(['number', 'date', 'month', 'week', 'time', 'datetime-local']);
function fieldSupportsSelection(field: Editable): boolean {
  if (field instanceof HTMLTextAreaElement) return true;
  // Type-allowlist first: a flipped non-text control (checkbox, range, …)
  // is not in NO_SELECTION_INPUT_TYPES but has no text selection either.
  if (!fieldStillEditable(field)) return false;
  try { return !NO_SELECTION_INPUT_TYPES.has(field.type); } catch { return false; }
}

/** Build-time snapshot of the window selection for the non-field Copy path:
 *  the captured string PLUS its range, so a selection changed behind an
 *  open menu (Ctrl+A, a new drag/range) is detected at activation instead
 *  of silently overwriting the clipboard with no-longer-selected text. */
interface SelectionSnapshot {
  text: string;
  startContainer: Node | null;
  startOffset: number | null;
  endContainer: Node | null;
  endOffset: number | null;
}
const snapshotWindowSelection = (textOverride?: string): SelectionSnapshot | null => {
  try {
    const sel = typeof window !== 'undefined' ? window.getSelection?.() : null;
    if (!sel) return null;
    const text = textOverride ?? sel.toString() ?? '';
    let startContainer: Node | null = null;
    let startOffset: number | null = null;
    let endContainer: Node | null = null;
    let endOffset: number | null = null;
    try {
      if (sel.rangeCount > 0) {
        const range = sel.getRangeAt(0);
        startContainer = range.startContainer;
        startOffset = range.startOffset;
        endContainer = range.endContainer;
        endOffset = range.endOffset;
      }
    } catch { startContainer = null; startOffset = null; endContainer = null; endOffset = null; }
    return { text, startContainer, startOffset, endContainer, endOffset };
  } catch { return null; }
};
const windowSelectionMatches = (snap: SelectionSnapshot): boolean => {
  try {
    const sel = typeof window !== 'undefined' ? window.getSelection?.() : null;
    if (!sel) return false;
    if ((sel.toString() ?? '') !== snap.text) return false;
    if (snap.startContainer) {
      if (!sel.rangeCount) return false;
      const range = sel.getRangeAt(0);
      return range.startContainer === snap.startContainer && range.startOffset === snap.startOffset
        && range.endContainer === snap.endContainer && range.endOffset === snap.endOffset;
    }
    return true;
  } catch { return false; }
};

/** Replaces the field's selection with `text` the way typing would (React sees the change). */
function insertText(field: Editable, text: string) {
  // Inert backstop: never mutate a hidden/inert field through the
  // setRangeText/native-setter fallbacks below (focus() no-ops there, but
  // the direct value writes would still land).
  if (fieldIsInert(field)) return;
  // Type-flip backstop: a field flipped to a non-text control behind the
  // menu must never be written through any path below (native setter +
  // synthetic input would corrupt it).
  if (!fieldStillEditable(field)) return;
  // Writable recheck (readOnly/disabled): the fallbacks below write the
  // value DIRECTLY (setRangeText / native setter), bypassing the native
  // editing gates — a field flipped readOnly behind the menu (or by a
  // focus handler during focusField below) must never be written.
  const fieldStillWritable = (): boolean => {
    try { return !field.readOnly && !fieldIsDisabled(field); } catch { return false; }
  };
  if (!fieldStillWritable()) return;
  // Native paste respects maxLength; the fallbacks below do not, so
  // truncate like native paste: the inserted text may fill only what the
  // selection replacement leaves of the limit (a whole-value native-setter
  // write replaces everything, so it may fill the whole limit). The cap
  // counts UTF-16 CODE UNITS (the HTML maxLength definition, like
  // `String.length`): counting code points overshot the limit for astral
  // text. The cut still never splits a surrogate pair — a cap landing
  // between a high and low surrogate drops the high half whole.
  const truncateToMaxLength = (toInsert: string, replacedUnits: number | null): string => {
    try {
      const maxLength = field.maxLength;
      if (typeof maxLength !== 'number' || maxLength < 0) return toInsert;
      const currentLength = (field.value ?? '').length;
      const allowed = replacedUnits === null
        ? maxLength
        : maxLength - Math.max(0, currentLength - replacedUnits);
      const cut = toInsert.slice(0, Math.max(0, allowed));
      // Never split a surrogate pair at the cut boundary.
      if (cut.length > 0) {
        const lastCode = cut.charCodeAt(cut.length - 1);
        if (lastCode >= 0xd800 && lastCode <= 0xdbff) return cut.slice(0, -1);
      }
      return cut;
    } catch { return toInsert; }
  };
  const selectedUnits = (): number | null => {
    try {
      const start = field.selectionStart;
      const end = field.selectionEnd;
      if (start === null || end === null) return null;
      return field.value.slice(start, end).length;
    } catch { return null; }
  };
  // The execCommand path truncates too (raw clipboard text used to bypass
  // maxLength entirely on the primary path).
  const execText = truncateToMaxLength(text, selectedUnits());
  // Verify focus LANDED before execCommand: a field whose focus() no-op'd
  // (hidden/inert) would otherwise let insertText replace the selection
  // of whatever element actually holds focus.
  if (!focusField(field)) return;
  // Focus handlers fired by focusField may have flipped the field
  // readOnly/disabled (or inert): recheck before any write path —
  // the entry inert check above predates focusField (round-52).
  if (!fieldStillWritable() || fieldIsInert(field)) return;
  let inserted = false;
  try { inserted = document.execCommand('insertText', false, execText); } catch { inserted = false; }
  if (inserted === true) return;
  if (!fieldStillEditable(field)) return;
  // Re-verify before the setRangeText / native-setter fallbacks: the
  // execCommand attempt above may have moved focus (or failed because
  // focus never landed) — neither fallback may write then.
  if (!focusLanded(field)) return;
  if (!fieldStillWritable() || fieldIsInert(field)) return;
  // Number/email (and similar) inputs have no usable selection/setRangeText API:
  // reading selectionStart or calling setRangeText throws InvalidStateError
  // (or yields null) there, which used to surface as a spurious "Could not
  // paste". Fall back to writing the value directly for those; textable
  // fields keep the selection-replacing behavior above the fallback.
  try {
    const start = field.selectionStart;
    const end = field.selectionEnd;
    if (start === null || end === null) throw new Error('selection API unavailable');
    field.setRangeText(truncateToMaxLength(text, selectedUnits() ?? (end - start)), start, end, 'end');
  } catch {
    // Write through the NATIVE value setter, bypassing React's tracked
    // instance setter: `field.value = text` updates React's value tracker to
    // the new text, so the synthetic 'input' below reads as "unchanged" and
    // the controlled onChange never fires (a pasted number was lost, and
    // invalid number text sanitized to '' with no onChange at all).
    const descriptor = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(field), 'value')
      ?? Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
    const truncated = truncateToMaxLength(text, null);
    // Number inputs sanitize invalid float text to '' in the native
    // setter: writing non-float text would CLEAR the field (and fire the
    // input event below as a change to empty). Native filtering instead:
    // write only when the whole text is a valid float (HTML grammar:
    // optional '-', digits/fraction, optional exponent) — '' stays
    // allowed for the Cut-clear path — otherwise no-op entirely.
    try {
      if (field instanceof HTMLInputElement && field.type === 'number'
        && truncated !== '' && !/^-?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?$/.test(truncated)) {
        return;
      }
    } catch { /* type unreadable: fall through to the write */ }
    // Final focus-landed check before the native setter itself: a
    // setRangeText failure path (or a focus yank during it) must not
    // convert into a direct value write on an unfocused field.
    if (!focusLanded(field)) return;
    if (!fieldStillWritable() || fieldIsInert(field)) return;
    if (descriptor?.set) descriptor.set.call(field, truncated);
    else field.value = truncated;
  }
  // Final inert recheck before the mutation-signalling dispatch
  // (round-52): a write path above whose handlers inerted the field
  // must not announce a change to it.
  if (fieldIsInert(field)) return;
  field.dispatchEvent(new Event('input', { bubbles: true }));
}

/** Menu entries for a right-click on `target`. */
export function contextMenuItems(
  target: EventTarget | null,
  actions: { next: () => void; togglePause: () => void; paused: boolean; canNext: boolean; openSettings: () => void },
): ContextMenuItem[] {
  const items: ContextMenuItem[] = [];
  const field = editableTarget(target);
  // Guarded selection read (round-53): a throwing getSelection()/
  // toString() (or a non-string result) reads as no selection instead
  // of escaping contextMenuItems before the menu can open.
  const selected = field ? '' : ((): string => {
    try {
      const text: unknown = window.getSelection()?.toString();
      return typeof text === 'string' ? text : '';
    } catch { return ''; }
  })();
  // contentEditable host (round-52): a right-click inside an editable
  // subtree gets the full Cut/Copy/Paste/Select-all set via the WINDOW
  // selection APIs below (there is no field.value/selectionStart).
  const ceHost = field ? null : contentEditableHostOf(target);
  if (field) {
    // Inert counts as disabled for every field command (Copy included).
    const inert = fieldIsInert(field);
    // Guarded build-time field reads (round-52): a throwing
    // readOnly/disabled/type getter must not escape contextMenuItems
    // (the menu would never open) — unreadable reads fail CLOSED
    // (disabled/readOnly, non-password type) for the build snapshot.
    // Fieldset-disabled counts as disabled (round-55): the `disabled`
    // IDL reflects only the field's OWN attribute, so a field inside a
    // disabled <fieldset> (past its first legend) read enabled here —
    // `:disabled` matching accounts for fieldset disabling. Guarded
    // fall back to the IDL read, then fail closed.
    const buildFieldDisabled = fieldIsDisabled(field);
    const buildFieldReadOnly = ((): boolean => { try { return !!field.readOnly; } catch { return true; } })();
    const buildFieldType = ((): string => { try { return field.type ?? ''; } catch { return ''; } })();
    const readOnly = buildFieldReadOnly || buildFieldDisabled || inert;
    const some = hasSelection(field);
    // Build-time snapshot: typing/Backspace behind a mouse-opened menu (focus
    // stays in the field) must not desync Cut/Copy — at activation the field
    // is verified against this snapshot and the command aborts on drift.
    let buildValue: string | null = null;
    try { buildValue = field.value; } catch { buildValue = null; }
    let buildSelStart: number | null = null;
    let buildSelEnd: number | null = null;
    try {
      if (field.selectionStart !== null && field.selectionEnd !== null) {
        buildSelStart = field.selectionStart;
        buildSelEnd = field.selectionEnd;
      }
    } catch { buildSelStart = null; buildSelEnd = null; }
    const fieldDriftedSinceBuild = (): boolean => {
      try { if (buildValue !== null && field.value !== buildValue) return true; } catch { /* unreadable */ }
      try {
        if (buildSelStart !== null && field.selectionStart !== buildSelStart) return true;
        if (buildSelEnd !== null && field.selectionEnd !== buildSelEnd) return true;
      } catch { /* selection API unavailable */ }
      return false;
    };
    // Field Cut/Copy: check the execCommand RESULT (it returns false on
    // engines without the command, and throws on some) and fall back to
    // the async clipboard API — the selection Copy below is hardened the
    // same way. Only a total failure (both paths) toasts.
    const runFieldCommand = async (command: 'cut' | 'copy') => {
      // Entry recheck (Paste has one): the field may have detached or
      // become non-editable between menu build and the click.
      if (!field.isConnected) return;
      // Stale-build guard: the field changed since the menu was built (typing
      // behind a mouse-opened menu) — clipboard content would be wrong.
      if (fieldDriftedSinceBuild()) return;
      // Disabled-drift aborts ALL field commands (Copy included — it used
      // to check only Cut, so Copy proceeded from a disabled field).
      // Inert is disabled-equivalent here too. A type flip to password
      // behind the menu blocks Cut/Copy too (both are disabled for
      // password fields at build/refresh time), and a flip to ANY
      // non-text type (checkbox/range/…) blocks every field command via
      // the editableTarget allowlist recheck.
      if (!fieldStillEditable(field) || fieldIsDisabled(field) || fieldIsInert(field) || field.type === 'password' || (command === 'cut' && field.readOnly)) return;
      // Verify focus LANDED before any execCommand/clipboard command: a
      // hidden/inert field's focus() no-ops, and execCommand('cut'|'copy')
      // would then act on whatever element actually holds focus.
      if (!focusField(field)) return;
      // Intent snapshot at start (same pattern as Paste below): after the
      // clipboard await, a detached field, a focus the user has since
      // moved, a CHANGED selection/value, or a field that stopped being
      // editable must not be written to — insertText(field, '') for Cut
      // would focus-yank the field back and delete whatever selection it
      // holds NOW (the clipboard would hold the OLD text). The body
      // exemption is gone for a not-field start: focus landing on <body>
      // from another element is a genuine move away, not a disable-drop
      // (an unchanged start focus — including an unchanged <body> — is
      // still not a loss, via the now===focusAtStart check).
      const focusAtStart = document.activeElement;
      let valueAtStart: string | null = null;
      try { valueAtStart = field.value; } catch { valueAtStart = null; }
      let selAtStart: { start: number; end: number } | null = null;
      try {
        if (field.selectionStart !== null && field.selectionEnd !== null) {
          selAtStart = { start: field.selectionStart, end: field.selectionEnd };
        }
      } catch { selAtStart = null; }
      const intentLost = (): boolean => {
        if (!field.isConnected) return true;
        if (!fieldStillEditable(field) || fieldIsDisabled(field) || fieldIsInert(field) || field.type === 'password' || (command === 'cut' && field.readOnly)) return true;
        if (valueAtStart !== null) {
          try { if (field.value !== valueAtStart) return true; } catch { /* unreadable: skip */ }
        }
        if (selAtStart) {
          try {
            if (field.selectionStart !== selAtStart.start || field.selectionEnd !== selAtStart.end) return true;
          } catch { /* selection API unavailable: skip */ }
        }
        const now = document.activeElement;
        if (now === field) return false;
        if (focusAtStart === field) return true;
        return now !== focusAtStart;
      };
      let ok = false;
      // Re-verify focus landed immediately before execCommand (the
      // snapshot reads above are synchronous, but a focus-event handler
      // fired by focus() may have moved focus again).
      if (!focusLanded(field)) return;
      // Intent recheck after focusField/focusLanded (round-48): a
      // focus-event handler may have changed the value/selection or
      // made the field non-editable after the snapshot above while
      // focus still lands back on the field — execCommand must not
      // act on that drifted intent.
      if (intentLost()) return;
      try { ok = typeof document.execCommand === 'function' && document.execCommand(command); }
      catch { ok = false; }
      if (ok === true) return;
      try {
        if (typeof navigator.clipboard?.writeText !== 'function') throw new Error('Clipboard is unavailable');
        // Intent recheck before the fallback selection read (round-48):
        // execCommand failing synchronously must not mask a drifted
        // selection/value the read below would then copy.
        if (intentLost()) return;
        const start = field.selectionStart;
        const end = field.selectionEnd;
        if (start === null || end === null) throw new Error('Could not read the selection');
        const text = field.value.slice(start, end);
        await navigator.clipboard.writeText(text);
        if (intentLost()) return;
        if (command === 'cut') insertText(field, '');
      } catch (err) {
        if (intentLost()) return;
        toast.error(err, command === 'cut' ? 'Could not cut' : 'Could not copy');
      }
    };
    items.push(
      { label: 'Cut', icon: <Scissors size={14} />, disabled: readOnly || !some || buildFieldType === 'password', run: () => runFieldCommand('cut') },
      { label: 'Copy', icon: <Copy size={14} />, disabled: buildFieldDisabled || inert || !some || buildFieldType === 'password', run: () => runFieldCommand('copy') },
      {
        label: 'Paste', icon: <ClipboardPaste size={14} />, disabled: readOnly,
        run: async () => {
          if (!field.isConnected || field.readOnly || fieldIsDisabled(field) || fieldIsInert(field) || !fieldStillEditable(field)) return;
          // Intent snapshot at start: paste only lands if the user has not
          // moved on during the clipboard await — a field that unmounted
          // (detached), stopped being editable, changed value/selection,
          // or lost focus to another control meanwhile must not be pasted
          // into (insertText would focus-yank it back and replace the NEW
          // selection), and a late rejection must not toast over whatever
          // replaced it. No body exemption for a not-field start (see
          // runFieldCommand): landing on <body> from another element is a
          // genuine move; an unchanged start focus is not a loss.
          const focusAtStart = document.activeElement;
          let valueAtStart: string | null = null;
          try { valueAtStart = field.value; } catch { valueAtStart = null; }
          let selAtStart: { start: number; end: number } | null = null;
          try {
            if (field.selectionStart !== null && field.selectionEnd !== null) {
              selAtStart = { start: field.selectionStart, end: field.selectionEnd };
            }
          } catch { selAtStart = null; }
          const intentLost = (): boolean => {
            if (!field.isConnected || field.readOnly || fieldIsDisabled(field) || fieldIsInert(field) || !fieldStillEditable(field)) return true;
            if (valueAtStart !== null) {
              try { if (field.value !== valueAtStart) return true; } catch { /* skip */ }
            }
            if (selAtStart) {
              try {
                if (field.selectionStart !== selAtStart.start || field.selectionEnd !== selAtStart.end) return true;
              } catch { /* skip */ }
            }
            const now = document.activeElement;
            if (now === field) return false;
            if (focusAtStart === field) return true;
            return now !== focusAtStart;
          };
          try {
            if (typeof navigator.clipboard?.readText !== 'function') throw new Error('Clipboard is unavailable');
            const text = await navigator.clipboard.readText();
            if (intentLost()) return;
            // An exactly-empty clipboard is a no-op: inserting '' would run
            // insertText with an empty string and DELETE the field's current
            // selection for no gain.
            if (text === '') return;
            insertText(field, text);
          } catch (err) {
            // intentLost covers the detached case too, and also a focus
            // move during the read: a late rejection must not toast over
            // whatever replaced the field.
            if (intentLost()) return;
            toast.error(err, 'Could not paste');
          }
        },
      },
      { label: 'Select all', icon: <TextSelect size={14} />, disabled: buildFieldDisabled || inert || !fieldSupportsSelection(field), run: () => { if (!field.isConnected || fieldIsDisabled(field) || fieldIsInert(field) || !fieldStillEditable(field) || !fieldSupportsSelection(field)) return; if (!focusField(field)) return; try { field.select(); } catch { /* selection API unavailable */ } } },
    );
  } else if (ceHost) {
    // contentEditable editing via the WINDOW selection APIs
    // (round-52): there is no field.value/selectionStart — Cut/Copy
    // read the live Range inside the host (clipboard write, Range
    // delete for Cut), Paste replaces the live Range with the
    // clipboard text at the caret, Select all ranges the host.
    // Inert counts as disabled, exactly like the field branch.
    const host = ceHost;
    const inert = fieldIsInert(host as unknown as Editable);
    const hostStillEditable = (): boolean => {
      try { return host.isConnected && elementIsContentEditable(host) && !fieldIsInert(host as unknown as Editable); } catch { return false; }
    };
    const ceSelection = (): { sel: Selection; range: Range; text: string } | null => {
      try {
        const sel = window.getSelection();
        if (!sel || sel.rangeCount === 0) return null;
        const range = sel.getRangeAt(0);
        if (!range) return null;
        let inside = false;
        try { inside = host.contains(range.startContainer) && host.contains(range.endContainer); } catch { inside = false; }
        if (!inside) return null;
        // Editable-host containment (round-53): DOM containment in the
        // host is not enough — a range inside a `contenteditable=false`
        // island within the host (or under a host that flipped) is not
        // an editable selection. Both endpoints' editable host must
        // BE this host.
        try {
          if (contentEditableHostOf(range.startContainer) !== host) return null;
          if (contentEditableHostOf(range.endContainer) !== host) return null;
        } catch { return null; }
        let text = '';
        try { text = range.toString(); } catch { text = ''; }
        return { sel, range, text };
      } catch { return null; }
    };
    const buildCeSnap = snapshotWindowSelection();
    const some = ((): boolean => { const s = ceSelection(); return !!s && s.text !== ''; })();
    const dispatchCeInput = (): void => { try { host.dispatchEvent(new Event('input', { bubbles: true })); } catch { /* input dispatch guarded */ } };
    const runCeCopyOrCut = async (command: 'cut' | 'copy') => {
      if (!hostStillEditable()) return;
      // Build-drift abort (field parity): a selection moved behind
      // the open menu must not copy/cut the stale text.
      if (buildCeSnap && buildCeSnap.text) {
        try { if (!windowSelectionMatches(buildCeSnap)) return; } catch { /* snapshot check unavailable */ }
      }
      const atStart = ceSelection();
      if (!atStart || atStart.text === '') return;
      // Range-identity snapshot captured NOW (round-53): primitive
      // container/offset values, so a live Range mutated during the
      // clipboard await below cannot move the goalposts.
      const atStartRangeSnap = ((): { startContainer: Node; startOffset: number; endContainer: Node; endOffset: number } | null => {
        try {
          return {
            startContainer: atStart.range.startContainer,
            startOffset: atStart.range.startOffset,
            endContainer: atStart.range.endContainer,
            endOffset: atStart.range.endOffset,
          };
        } catch { return null; }
      })();
      if (!atStartRangeSnap) return;
      try {
        if (typeof navigator.clipboard?.writeText !== 'function') throw new Error('Clipboard is unavailable');
        await navigator.clipboard.writeText(atStart.text);
      } catch (err) {
        let copied = false;
        try {
          const nowSel = ceSelection();
          if (!nowSel || nowSel.text !== atStart.text) return;
          if (typeof document.execCommand === 'function') copied = document.execCommand('copy') === true;
        } catch { copied = false; }
        if (!copied) {
          if (hostStillEditable()) toast.error(err, command === 'cut' ? 'Could not cut' : 'Could not copy');
          return;
        }
      }
      if (command === 'copy') return;
      if (!hostStillEditable()) return;
      const nowSel = ceSelection();
      if (!nowSel || nowSel.text !== atStart.text) return;
      // Range-IDENTITY recheck (round-53): the post-clipboard range
      // must be the very range captured at start (same containers +
      // offsets), not merely a different range that happens to hold
      // the same text — deleteContents on the wrong range would cut
      // the wrong content.
      try {
        if (nowSel.range.startContainer !== atStartRangeSnap.startContainer
          || nowSel.range.startOffset !== atStartRangeSnap.startOffset
          || nowSel.range.endContainer !== atStartRangeSnap.endContainer
          || nowSel.range.endOffset !== atStartRangeSnap.endOffset) return;
      } catch { return; }
      try {
        nowSel.range.deleteContents();
        try { nowSel.sel.removeAllRanges(); nowSel.sel.addRange(nowSel.range); } catch { /* caret collapse best-effort */ }
      } catch (err) {
        if (hostStillEditable()) toast.error(err, 'Could not cut');
        return;
      }
      dispatchCeInput();
    };
    items.push(
      { label: 'Cut', icon: <Scissors size={14} />, disabled: inert || !some, run: () => runCeCopyOrCut('cut') },
      { label: 'Copy', icon: <Copy size={14} />, disabled: inert || !some, run: () => runCeCopyOrCut('copy') },
      {
        label: 'Paste', icon: <ClipboardPaste size={14} />, disabled: inert,
        run: async () => {
          if (!hostStillEditable()) return;
          const atStart = ceSelection();
          if (!atStart) return;
          const startSnap = snapshotWindowSelection();
          try {
            if (typeof navigator.clipboard?.readText !== 'function') throw new Error('Clipboard is unavailable');
            const text = await navigator.clipboard.readText();
            if (text === '') return;
            if (!hostStillEditable()) return;
            if (startSnap && !windowSelectionMatches(startSnap)) return;
            const nowSel = ceSelection();
            if (!nowSel) return;
            nowSel.range.deleteContents();
            const node = document.createTextNode(text);
            nowSel.range.insertNode(node);
            try {
              nowSel.range.setStartAfter(node);
              nowSel.range.collapse(true);
              nowSel.sel.removeAllRanges();
              nowSel.sel.addRange(nowSel.range);
            } catch { /* caret placement best-effort */ }
          } catch (err) {
            if (!hostStillEditable()) return;
            // Drift-check before the toast (round-54): a rejection
            // landing after the selection moved during the clipboard
            // await must not toast over whatever replaced the paste
            // target (success-path parity at the snapshot recheck).
            try { if (startSnap && !windowSelectionMatches(startSnap)) return; } catch { /* check unavailable: toast stands */ }
            toast.error(err, 'Could not paste');
            return;
          }
          dispatchCeInput();
        },
      },
      {
        label: 'Select all', icon: <TextSelect size={14} />, disabled: inert,
        run: () => {
          if (!hostStillEditable()) return;
          try { host.focus(); } catch { /* focus guarded: selection still applies */ }
          try {
            const sel = window.getSelection();
            if (!sel) return;
            const range = document.createRange();
            range.selectNodeContents(host);
            sel.removeAllRanges();
            sel.addRange(range);
          } catch { /* selection API unavailable */ }
        },
      },
    );
  } else if (selected) {
    // Build-time selection snapshot (string + range): revalidated at
    // activation below, so a selection changed behind the open menu
    // (Ctrl+A / a new range) aborts instead of copying the stale text.
    const buildSelectionSnap = snapshotWindowSelection(selected);
    items.push({
      label: 'Copy', icon: <Copy size={14} />,
      run: async () => {
        if (buildSelectionSnap) {
          if (!windowSelectionMatches(buildSelectionSnap)) return;
        } else {
          try { if ((window.getSelection()?.toString() ?? '') !== selected) return; } catch { /* snapshot already captured */ }
        }
        // `navigator.clipboard` may be undefined (WebKitGTK/WKWebView
        // without the async clipboard API): accessing `.writeText` threw
        // synchronously and escaped uncaught instead of reaching the
        // "Could not copy" toast (with the menu already closed).
        try {
          if (typeof navigator.clipboard?.writeText !== 'function') throw new Error('Clipboard is unavailable');
          await navigator.clipboard.writeText(selected);
        } catch (err) {
          // Legacy fallback (field-path parity): older WebViews without
          // the async clipboard (or a denied writeText) can still copy
          // the verified selection via execCommand. Re-verify the
          // selection first — it may have drifted during the await.
          let copied = false;
          try {
            if (buildSelectionSnap) {
              if (!windowSelectionMatches(buildSelectionSnap)) return;
            } else if ((window.getSelection()?.toString() ?? '') !== selected) {
              return;
            }
            if (typeof document.execCommand === 'function') copied = document.execCommand('copy') === true;
          } catch { copied = false; }
          if (!copied) toast.error(err, 'Could not copy');
        }
      },
    });
  }
  items.push(
    { label: 'Next wallpaper', icon: <SkipForward size={14} />, disabled: !actions.canNext, run: actions.next },
    { label: actions.paused ? 'Resume all' : 'Pause all', icon: actions.paused ? <Play size={14} /> : <Pause size={14} />, run: actions.togglePause },
    { label: 'Settings', icon: <Settings size={14} />, run: actions.openSettings },
  );
  return items;
}

export const ContextMenu: React.FC<{ onOpenSettings: () => void }> = ({ onOpenSettings }) => {
  const [menu, setMenu] = useState<{ x: number; y: number; items: ContextMenuItem[]; instance: number; keyboardInvoked?: boolean; wallpaperMonitorId?: string | null } | null>(null);
  // Live wallpaper state for the open menu's Next/Pause items: the items
  // are built once at open (canNext/paused frozen then), so subscribe to
  // the monitors slice + the shared Next-pending registry (PlaybackBar
  // parity) and refresh those items while the menu stays open.
  const liveMonitors = useAppStore((s) => s.monitors);
  // Drawn-keyed pending (PlaybackBar parity): the shared Next claim is
  // keyed by the DRAWN monitor (strong-evidence span source when
  // spanning), not the menu's carrier — resolved inside the selector
  // from live state so a routing flip re-keys the subscription.
  const menuCarrierMonitorId = menu?.wallpaperMonitorId ?? null;
  const drawnNextMonitorId = useAppStore((s) => {
    try {
      if (!menuCarrierMonitorId) return null;
      return drawnRoutingSnapshotForMonitor(s, menuCarrierMonitorId).drawnMonitorId ?? menuCarrierMonitorId;
    } catch { return menuCarrierMonitorId; }
  });
  const liveNextPending = usePlaybackNextPending(drawnNextMonitorId);
  // Open-instance counter: the escape-layer effect keys on this identity,
  // NOT the menu object — an in-menu right-click reposition replaces the
  // object and would otherwise pop/re-push the layer, stealing top from a
  // newer layer pushed meanwhile (Escape then closed the menu and restored
  // focus behind the newer layer).
  const menuInstanceSeqRef = useRef(0);
  const [highlight, setHighlight] = useState(-1);
  // Keyboard-active highlighting: arrow-key navigation owns the highlight
  // until a REAL pointer move, so a hovered row (mouseenter from a cursor
  // resting over the opened menu) cannot steal it — Enter/Arrows then act
  // on the keyboard-highlighted row, not the hovered one.
  const [keyboardActive, setKeyboardActive] = useState(false);
  // Latest-value mirrors for the document-level navigation handler below,
  // which runs from the menu-instance effect while focus stays on the
  // opener (the list is no longer focused on open).
  const highlightRef = useRef(-1);
  highlightRef.current = highlight;
  const menuRef = useRef(menu);
  menuRef.current = menu;
  const listRef = useRef<HTMLUListElement>(null);
  const openerRef = useRef<HTMLElement | null>(null);
  const layerRef = useRef<symbol | null>(null);
  // Closing generation: set the moment activation/close starts, cleared
  // only when a NEW menu opens. A synchronous `input` event from the
  // activation itself (execCommand('cut')/insertText dispatch during
  // run()) reaches the capture drift listener BEFORE the close renders —
  // the refresh must no-op then instead of re-enqueueing a rebuilt menu
  // over the setMenu(null) and resurrecting the closed menu.
  const menuClosingRef = useRef(false);
  const swallowerCleanupRef = useRef<(() => void) | null>(null);
  // Opener field snapshot at menu-build time (item: live Cut/Copy refresh).
  const buildFieldSnapshotRef = useRef<{ field: Editable; value: string | null; start: number | null; end: number | null } | null>(null);
  // Non-field selection snapshot at menu-build time: selectionchange drift
  // (Ctrl+A behind the menu) refreshes the Copy item from this, instead of
  // bailing just because there is no field snapshot.
  const buildSelectionSnapshotRef = useRef<SelectionSnapshot | null>(null);
  // ContentEditable host at menu-build time (round-53): activateMenuItem
  // verifies THIS host is still the editable host (connected, editable,
  // non-inert) before closing/running any CE command.
  const buildCeHostRef = useRef<HTMLElement | null>(null);
  const close = useCallback(() => { menuClosingRef.current = true; setMenu(null); }, []);
  /** Close and give keyboard focus back to whatever opened the menu. */
  const closeAndRestore = useCallback(() => {
    menuClosingRef.current = true;
    setMenu(null);
    // A <body> opener is NO opener (its focus() trivially "lands" on
    // <body> itself, bypassing the heading fallback below).
    const rawOpener = openerRef.current;
    const opener = rawOpener && rawOpener !== document.body && rawOpener !== document.documentElement ? rawOpener : null;
    // Guarded opener state reads (round-51): a throwing disabled/isConnected
    // getter on a foreign opener must fail CLOSED (skip the opener restore,
    // fall through to the heading fallback) instead of escaping the close.
    const openerDisabled = ((): boolean => {
      if (!opener) return false;
      try { return (opener as HTMLButtonElement).disabled === true; } catch { return true; }
    })();
    const openerConnected = ((): boolean => {
      if (!opener) return false;
      try { return !!opener.isConnected; } catch { return false; }
    })();
    if (opener && openerConnected && !openerDisabled) {
      // Selection-preserving restore focus (round-50): save the
      // opener field's selection BEFORE focus() (which can move the
      // caret, e.g. WKWebView) and restore it after landing — only
      // when the field still holds the same value (see
      // captureFieldSelection). Guarded: a throwing focus() on a
      // foreign opener falls through to the heading fallback below
      // instead of escaping the close.
      const openerSelection = captureFieldSelection(opener);
      // CE selection preservation (round-56, field parity): focusing a
      // CE opener collapses the window selection to a caret at the host
      // start, which would mute the very CE command this close is about
      // to run (its build-snapshot drift check would abort). Snapshot
      // the live range before focus and put it back after landing.
      const openerCeSelection = ((): SelectionSnapshot | null => {
        try {
          if (!elementIsContentEditable(opener) && contentEditableHostOf(opener) === null) return null;
          return snapshotWindowSelection();
        } catch { return null; }
      })();
      let openerFocused = false;
      try { opener.focus(); } catch { /* throwing focus: landed check below still judges */ }
      try { openerFocused = document.activeElement === opener; } catch { openerFocused = false; }
      if (openerFocused) {
        restoreFieldSelection(opener, openerSelection);
        if (openerCeSelection?.startContainer && openerCeSelection.startOffset !== null
          && openerCeSelection.endContainer && openerCeSelection.endOffset !== null) {
          try {
            const sel = window.getSelection();
            if (sel) {
              const range = document.createRange();
              range.setStart(openerCeSelection.startContainer, openerCeSelection.startOffset);
              range.setEnd(openerCeSelection.endContainer, openerCeSelection.endOffset);
              sel.removeAllRanges();
              sel.addRange(range);
            }
          } catch { /* selection restore best-effort */ }
        }
        return;
      }
    }
    // Fallback chain: a disabled/stale/hidden opener's focus() no-ops and
    // would strand focus on <body>. When focus is stranded (body, or the
    // unmounting menu list), land on the view heading instead.
    let active: Element | null = null;
    try { active = document.activeElement; } catch { active = null; }
    // Guarded containment (round-51): a throwing contains() reads as "not in
    // the menu list" instead of escaping the close before the fallback runs.
    let activeInMenuList = false;
    if (active) {
      try { activeInMenuList = !!listRef.current?.contains(active as Node); } catch { activeInMenuList = false; }
    }
    if (!active || active === document.body || activeInMenuList) {
      // Guarded fallback focus (round-50 per-leg): a throwing
      // querySelector/focus() must not escape the close (the
      // activation sequence's run() leg still has to execute).
      try { document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]')?.focus(); } catch { /* fallback guarded */ }
    }
  }, []);

  // Next-wallpaper runner factory: the closure resolves its monitor AT
  // CALL TIME from the live menu state (menuRef.wallpaperMonitorId, which
  // the refresh below persists when it re-derives a monitor the build
  // missed), falling back to the build-time id it was created with. A
  // build-time-null monitor therefore no longer silently no-ops after a
  // refresh enables the item — and the refresh also REBUILDS this runner
  // with the re-derived id (see the live-refresh effect), so neither the
  // captured value nor the state can be stale at activation.
  const buildNextRun = useCallback((buildMonitorId: string | null) => () => {
    const liveMonitorId = ((): string | null => {
      try { return menuRef.current?.wallpaperMonitorId ?? buildMonitorId; } catch { return buildMonitorId; }
    })();
    if (!liveMonitorId) return;
    // Routing snapshot at CLAIM time (PlaybackBar/SourceDetails parity):
    // the shared claim is keyed by the DRAWN monitor (strong-evidence
    // span source when spanning), not the menu's carrier — keying the
    // carrier let both this menu and another surface advance the drawn
    // source. The advance itself still targets the carrier; clearance
    // below compares only against this captured drawn entry.
    let routingSnap: DrawnRoutingSnapshot;
    try {
      routingSnap = drawnRoutingSnapshotForMonitor(useAppStore.getState(), liveMonitorId);
    } catch {
      routingSnap = { drawnMonitorId: liveMonitorId, drawsSpan: false, routingEpoch: `${liveMonitorId}:?`, itemId: null };
    }
    const claimMonitorId = routingSnap.drawnMonitorId ?? liveMonitorId;
    // Shared per-monitor Next claim (SourceDetails registry): a Next
    // already in flight from the drawer/PlaybackBar must not be
    // double-advanced by this menu. A claim begun meanwhile toasts
    // instead of silently returning (the menu may already have
    // closed by activation time).
    const claim = tryBeginPlaybackNext(claimMonitorId);
    if (claim === null) {
      toast.error(new Error('A wallpaper advance is already in progress for this display.'), 'Next wallpaper');
      return;
    }
    // 8s failsafe release (other claim holders' parity): a hung
    // playbackNext invoke must not wedge the shared claim forever
    // (every surface's Next disabled for the session). Cleared on
    // settle; token-guarded so a late settle after the failsafe
    // cannot release a NEWER claim for this monitor.
    let failsafeReleased = false;
    // Guarded failsafe scheduling (round-52): a throwing
    // window.setTimeout must not escape AFTER the claim landed —
    // the claim would leak forever (every surface's Next disabled).
    // Unguarded clearTimeout legs likewise degrade to no-ops.
    let failsafeTimer: number | undefined;
    try {
      failsafeTimer = window.setTimeout(() => {
        failsafeReleased = true;
        endPlaybackNext(claimMonitorId, claim);
      }, 8000);
    } catch { failsafeTimer = undefined; }
    const clearFailsafeTimer = (): void => {
      if (failsafeTimer === undefined) return;
      try { window.clearTimeout(failsafeTimer); } catch { /* clear guarded */ }
    };
    let nextResult: Promise<void>;
    try {
      nextResult = useAppStore.getState().playbackNext(liveMonitorId);
    } catch (err) {
      clearFailsafeTimer();
      endPlaybackNext(claimMonitorId, claim);
      toast.error(err, 'Could not go to the next one');
      return;
    }
    // Claim release in `finally` on throw (round-52): any synchronous
    // throw from the promise wiring below (a hostile thenable, a
    // throwing .catch/.finally hop) releases this claim immediately
    // instead of wedging the shared Next registry until the failsafe.
    try {
    Promise.resolve(nextResult)
      .catch(async (err) => {
        // Landed-verification loop before any toast/release (PlaybackBar
        // parity): a rejected advance may have LANDED with only its
        // follow-up report failing — toasting + releasing immediately
        // would false-error over a working advance. Re-read live state
        // until a snapshot lands: landed+missing carrier = disconnect
        // (suppress); landed with a moved DRAWN item identity = the
        // advance worked (warn only); landed with the same identity is
        // a real failure (fall through to the toast). Attempts exhausted
        // without landing also fall through to the error. The failsafe
        // releasing the claim mid-loop makes this catch stale: return
        // silently instead of toasting over a newer attempt.
        if (failsafeReleased) return;
        for (let attempt = 0; attempt < 3; attempt += 1) {
          const landed = await refreshLiveLandedForNext(liveMonitorId);
          if (failsafeReleased) return;
          let freshItem: string | null = routingSnap.itemId;
          let freshMonitorMissing = false;
          try {
            const fresh = useAppStore.getState();
            const freshMonitor = Array.isArray(fresh.monitors)
              ? fresh.monitors.find((x) => { try { return !!x && x.monitorId === liveMonitorId; } catch { return false; } })
              : undefined;
            if (!freshMonitor) {
              freshMonitorMissing = true;
            } else {
              freshItem = capturedDrawnItemId(fresh, routingSnap);
            }
          } catch { freshMonitorMissing = false; }
          if (freshMonitorMissing) {
            if (landed) return;
            continue;
          }
          if (freshItem !== routingSnap.itemId) {
            console.warn('Advanced but the next-item report failed', err);
            return;
          }
          if (landed) break;
        }
        if (!failsafeReleased) toast.error(err, 'Could not go to the next one');
      })
      .finally(() => {
        clearFailsafeTimer();
        endPlaybackNext(claimMonitorId, claim);
      });
    } catch (err) {
      // Synchronous wiring throw: release the claim here (the async
      // .finally above owns release only once wiring succeeded).
      clearFailsafeTimer();
      endPlaybackNext(claimMonitorId, claim);
      toast.error(err, 'Could not go to the next one');
      return;
    }
  }, []);

  // Live Cut/Copy refresh for mouse-opened menus: focus stays in the opener
  // field, so typing/Backspace/selection changes behind the menu drift from
  // the build snapshot. Recompute Cut/Copy disabled from CURRENT field state
  // (drifted => disabled) and return whether drifted (activation must abort).
  const refreshMenuForFieldDrift = useCallback((): boolean => {
    // Closing (activation started): no-op — never re-enqueue a rebuilt
    // menu over the pending close (see menuClosingRef).
    if (menuClosingRef.current) return true;
    const snap = buildFieldSnapshotRef.current;
    if (!snap) {
      // Non-field menus: drift is the WINDOW selection moving away from
      // the build snapshot (Ctrl+A behind the menu, a new range). Refresh
      // the Copy item (disabled on drift) and report drift so activation
      // aborts instead of copying the stale build-time text.
      const selSnap = buildSelectionSnapshotRef.current;
      if (!selSnap) return false;
      const drifted = !windowSelectionMatches(selSnap);
      let ceBuildHostStale = false;
      const currentSel = menuRef.current;
      if (currentSel) {
        // CE menus (a Cut item rides alongside Copy — round-53): Cut
        // disables on drift exactly like Copy, and both keep their
        // inert/no-live-selection disabled reasons instead of the
        // bare drifted flag re-enabling them. Plain-selection menus
        // (Copy only) keep the drift-only rule.
        const hasCutItem = currentSel.items.some((it) => it.label === 'Cut');
        let ceSelectionEmpty = false;
        let ceInertNow = false;
        if (hasCutItem) {
          try {
            const liveSel = window.getSelection();
            const liveText: unknown = liveSel?.toString();
            ceSelectionEmpty = typeof liveText !== 'string' || liveText === '';
            if (liveSel && liveSel.rangeCount > 0) {
              const liveHost = contentEditableHostOf(liveSel.getRangeAt(0).startContainer);
              if (liveHost) ceInertNow = fieldIsInert(liveHost as unknown as Editable);
            }
          } catch { ceSelectionEmpty = true; }
          // Build host still editable (round-56): the LIVE-host check above
          // only judges where the selection sits NOW — a build host flipped
          // non-editable behind the menu (contenteditable removed/false)
          // with the selection unmoved reads no drift and no inert, leaving
          // Cut/Copy/Paste/Select-all enabled against a dead host. The
          // build host must still BE the editable host (connected,
          // contenteditable, its own editable host); stale folds into the
          // inert leg (disables every CE item) and counts as drift.
          const buildHost = buildCeHostRef.current;
          if (buildHost) {
            try {
              ceBuildHostStale = !buildHost.isConnected || !elementIsContentEditable(buildHost)
                || elementExplicitlyNonEditable(buildHost) || contentEditableHostOf(buildHost) !== buildHost;
            } catch { ceBuildHostStale = true; }
            if (ceBuildHostStale) ceInertNow = true;
          }
        }
        let changed = false;
        const nextItems = currentSel.items.map((it) => {
          if (it.label !== 'Copy' && it.label !== 'Cut' && it.label !== 'Paste' && it.label !== 'Select all') return it;
          // CE drift disables Paste/Select-all too (round-54): on a CE
          // menu, drifted window selection or a now-inert host means
          // the Paste/Select-all runs would act on a host/selection
          // the user has moved away from — disable them alongside
          // Cut/Copy (selection-emptiness alone does not disable
          // them: Paste/Select-all need no existing selection).
          // Plain-selection menus (Copy only) keep the drift-only rule.
          const disabled = it.label === 'Paste' || it.label === 'Select all'
            ? (hasCutItem ? (drifted || ceInertNow) : it.disabled)
            : (hasCutItem ? (drifted || ceSelectionEmpty || ceInertNow) : drifted);
          if (it.disabled === disabled) return it;
          changed = true;
          return { ...it, disabled };
        });
        if (changed) {
          setMenu({ ...currentSel, items: nextItems });
          const h = highlightRef.current;
          if (h >= 0 && nextItems[h]?.disabled) setHighlight(-1);
        }
      }
      return drifted || ceBuildHostStale;
    }
    const field = snap.field;
    // Guarded field snapshots (round-51, build-helper parity): connected /
    // disabled / readOnly / password read ONCE here in guarded legs — the
    // refresh map below must never re-read a throwing getter per item.
    // Unreadable connected/disabled/readOnly fail CLOSED (treated as
    // disconnected/disabled/readOnly, blocking the command); password
    // unreadable reads false (the type-flip leg already blocks on it).
    const fieldConnectedNow = ((): boolean => {
      try { return !!field.isConnected; } catch { return false; }
    })();
    const fieldDisabledNow = fieldIsDisabled(field);
    const fieldReadOnlyNow = ((): boolean => {
      try { return !!field.readOnly; } catch { return true; }
    })();
    const fieldIsPasswordNow = ((): boolean => {
      try { return field.type === 'password'; } catch { return false; }
    })();
    let drifted = !fieldConnectedNow;
    // Null snapshot value = unreadable at build (round-52): only a
    // readable build value can drift — '' must not pose as the value.
    try { if (snap.value !== null && field.isConnected && field.value !== snap.value) drifted = true; } catch { /* unreadable */ }
    try {
      if (snap.start !== null && field.selectionStart !== snap.start) drifted = true;
      if (snap.end !== null && field.selectionEnd !== snap.end) drifted = true;
    } catch { /* selection API unavailable */ }
    // Disabled-drift counts as drift for EVERY field command: a field
    // merely disabled after build must abort (Copy included), not just
    // value/selection/connection changes. Inert is disabled-equivalent.
    let disabledDrift = false;
    let inertDrift = false;
    try { disabledDrift = fieldConnectedNow && fieldIsDisabled(field); } catch { disabledDrift = false; }
    try { inertDrift = !!field.isConnected && fieldIsInert(field); } catch { inertDrift = false; }
    // Type-flip drift: flipped to a non-text control behind the menu —
    // every field command must re-disable (and activation must abort).
    let typeDrift = false;
    try { typeDrift = !!field.isConnected && !fieldStillEditable(field); } catch { typeDrift = false; }
    const inertNow = inertDrift;
    const current = menuRef.current;
    if (current && fieldConnectedNow) {
      const hasSel = hasSelection(field);
      let changed = false;
      const nextItems = current.items.map((it) => {
        let disabled: boolean;
        if (it.label === 'Cut') disabled = drifted || typeDrift || fieldDisabledNow || inertNow || !hasSel || fieldIsPasswordNow || fieldReadOnlyNow;
        else if (it.label === 'Copy') disabled = drifted || typeDrift || fieldDisabledNow || inertNow || !hasSel || fieldIsPasswordNow;
        else if (it.label === 'Paste') disabled = typeDrift || fieldReadOnlyNow || fieldDisabledNow || inertNow;
        else if (it.label === 'Select all') disabled = typeDrift || fieldDisabledNow || inertNow || !fieldSupportsSelection(field);
        else return it;
        if (it.disabled === disabled) return it;
        changed = true;
        return { ...it, disabled };
      });
      if (changed) {
        setMenu({ ...current, items: nextItems });
        const h = highlightRef.current;
        if (h >= 0 && nextItems[h]?.disabled) setHighlight(-1);
      }
    } else if (current && !fieldConnectedNow) {
      const fieldLabels = ['Cut', 'Copy', 'Paste', 'Select all'];
      const nextItems = current.items.map((it) => fieldLabels.includes(it.label) ? { ...it, disabled: true } : it);
      if (nextItems.some((it, i) => it.disabled !== current.items[i].disabled)) setMenu({ ...current, items: nextItems });
      // Repair the highlight in this branch too (parity with the selection /
      // connected-field branches above): activedescendant must never keep
      // pointing at a now-disabled item, or Enter dead-ends on it.
      const h = highlightRef.current;
      if (h >= 0 && nextItems[h]?.disabled) setHighlight(-1);
    }
    return drifted || disabledDrift || inertDrift || typeDrift;
  }, []);

  // Live refresh of the wallpaper items (Next disabled / Pause-Resume
  // label) while the menu is open: canNext/paused were frozen at build,
  // so a Next claim begun meanwhile (another surface) or a pause flip
  // must disable/rename the items instead of letting a stale-enabled
  // Next silently no-op at its claim.
  useEffect(() => {
    if (menuClosingRef.current) return;
    const current = menuRef.current;
    if (!current) return;
    let monitorId = current.wallpaperMonitorId ?? null;
    if (!Array.isArray(liveMonitors)) return;
    // Re-derive the monitor when the build captured none (monitors not
    // loaded yet at build): selected ?? primary ?? first, guarded like
    // the reads below, and persisted into the menu state on settle so
    // later refreshes (and the Next-pending subscription) key off it
    // instead of returning forever on the stale null.
    if (!monitorId) {
      try {
        const selectedId = useAppStore.getState().selectedMonitorId;
        const picked = liveMonitors.find((m) => { try { return !!m && selectedId != null && m.monitorId === selectedId; } catch { return false; } })
          ?? liveMonitors.find((m) => { try { return !!m?.isPrimary; } catch { return false; } })
          ?? liveMonitors[0];
        try { monitorId = picked?.monitorId ?? null; } catch { monitorId = null; }
      } catch { monitorId = null; }
      if (!monitorId) return;
    }
    let pausedLive = false;
    let canNextLive = false;
    try {
      pausedLive = liveMonitors.length > 0 && liveMonitors.every((m) => { try { return !!m?.userPaused; } catch { return false; } });
      // Drawn-keyed kind/pending (PlaybackBar parity): the drawn entry's
      // source kind decides rotatability and the drawn monitor's shared
      // claim decides pending — the carrier's own kind/claim would miss
      // a span-routed draw (and falsely hit an unrelated carrier claim).
      const drawnSnap = drawnRoutingSnapshotForMonitor(useAppStore.getState(), monitorId);
      const drawnId = drawnSnap.drawnMonitorId ?? monitorId;
      const mon = liveMonitors.find((m) => { try { return !!m && m.monitorId === drawnId; } catch { return false; } });
      let kind: unknown;
      try { kind = mon?.activeSource?.kind; } catch { kind = undefined; }
      canNextLive = !!mon && (kind === 'photo_api' || kind === 'playlist') && !isPlaybackNextPending(drawnId);
    } catch { return; }
    let changed = false;
    let hasWallpaperItem = false;
    const monitorRederived = (current.wallpaperMonitorId ?? null) !== monitorId;
    const nextItems = current.items.map((it) => {
      if (it.label === 'Next wallpaper') {
        hasWallpaperItem = true;
        // Rebuild the run closure with the live monitor whenever the
        // item flips OR the monitor was re-derived since build (the
        // build closure captured a null/stale monitor and would
        // silently return at activation even after this refresh
        // enables the item).
        if (it.disabled === !canNextLive && !monitorRederived) return it;
        changed = true;
        return { ...it, disabled: !canNextLive, run: buildNextRun(monitorId) };
      }
      if (it.label === 'Pause all' || it.label === 'Resume all') {
        hasWallpaperItem = true;
        const label = pausedLive ? 'Resume all' : 'Pause all';
        if (it.label === label) return it;
        changed = true;
        return { ...it, label, icon: pausedLive ? <Play size={14} /> : <Pause size={14} /> };
      }
      return it;
    });
    if (!hasWallpaperItem) return;
    // Persist a re-derived monitor id even when no item flipped, so the
    // refresh stops re-deriving (and the Next subscription keys follow).
    if (!changed && (current.wallpaperMonitorId ?? null) === monitorId) return;
    setMenu({ ...current, items: nextItems, wallpaperMonitorId: monitorId });
    const h = highlightRef.current;
    if (h >= 0 && nextItems[h]?.disabled) setHighlight(-1);
    // liveNextPending is the subscription trigger (the registry snapshot
    // changed); canNextLive already folds in isPlaybackNextPending.
    // drawnNextMonitorId is a trigger too: a span-routing flip re-keys
    // the drawn monitor (kind/pending read inside from live state)
    // even when the monitors array and the pending boolean are
    // unchanged, and without it the Next item keeps the stale ruling.
  }, [liveMonitors, liveNextPending, drawnNextMonitorId, menu?.instance, buildNextRun]);

  // Held-key repeat swallower, armed when an Enter/Space press ACTIVATES a
  // menu item: that first press closes+unmounts the menu and restores
  // focus to the opener, so the SAME held press's auto-repeats (and, for
  // Space, its activating keyup) land on the opener — re-clicking it,
  // re-submitting its form, or inserting spaces into its field. The ul's
  // own `event.repeat` guard can never see those (the ul is gone). Watch
  // capture-phase on document: swallow repeat keydowns of the arming key
  // and the arming press's own keyup, both regardless of target while
  // armed, and remove both listeners at that keyup.
  const armRepeatSwallower = useCallback((activationKey: string) => {
    // Armed unconditionally (no opener/fallback targeting): closeAndRestore
    // may land focus on the opener, the view heading, <body>, or wherever
    // a synchronous restore/focusin chain settles — the held press's
    // repeats and its keyup are THE arming press wherever they land, so
    // both are swallowed target-blind while armed (below).
    function cleanup(): void {
      // Per-leg guarded (round-50): one throwing remove/clear must
      // not skip the remaining legs or the ref reset.
      try { window.removeEventListener('keydown', onRepeatKeyDown, true); } catch { /* leg guarded */ }
      try { window.removeEventListener('keyup', onRepeatKeyUp, true); } catch { /* leg guarded */ }
      try { window.removeEventListener('blur', cleanup); } catch { /* leg guarded */ }
      try { window.clearTimeout(safetyTimer); } catch { /* leg guarded */ }
      try { if (swallowerCleanupRef.current === cleanup) swallowerCleanupRef.current = null; } catch { /* ref guarded */ }
    }
    const onRepeatKeyDown = (event: KeyboardEvent): void => {
      if (!event.repeat || event.key !== activationKey) return;
      // While armed, swallow repeats regardless of target (capture on window):
      // they are the arming press auto-repeating, wherever focus landed.
      event.preventDefault();
      event.stopPropagation();
      event.stopImmediatePropagation();
      // Re-arm the safety deadline on EACH swallowed repeat: a press held
      // past the fixed 5s arm would otherwise expire mid-hold and let a
      // later repeat (or the keyup) through to the opener. The keyup (or
      // blur) still cleans up; the timer only bounds a missed keyup,
      // measured from the LAST repeat. Guarded (round-50): a throwing
      // clear/setTimeout keeps the swallow armed (keyup/blur cleanup
      // still applies) instead of escaping the keydown handler.
      try { window.clearTimeout(safetyTimer); } catch { /* re-arm guarded */ }
      try { safetyTimer = window.setTimeout(cleanup, 5000); } catch { /* keep prior timer id: keyup/blur cleanup stands */ }
    };
    const onRepeatKeyUp = (event: KeyboardEvent): void => {
      if (event.key !== activationKey) return;
      // Swallow the arming press's keyup while armed REGARDLESS of target
      // (keydown-repeat parity): wherever focus landed during the hold,
      // this keyup is that same press ending — a Space keyup reaching a
      // focused button would re-click it, and the opener/fallback
      // targeting missed every other landing spot. Then disarm.
      event.preventDefault();
      event.stopPropagation();
      event.stopImmediatePropagation();
      cleanup();
    };
    // Safety timeout + blur cleanup: a missed keyup (Alt-Tab away and back)
    // must not leak this listener swallowing the next genuine Space keyup.
    // Re-armed per swallowed repeat above (a held press can outlast 5s).
    // Per-leg guarded (round-50): a throwing setTimeout must not skip
    // the listener registrations — the swallower still arms (keyup/
    // blur cleanup bounds it) and the activation's run() leg is never
    // skipped by this arm.
    let safetyTimer: number | undefined;
    try { safetyTimer = window.setTimeout(cleanup, 5000); } catch { safetyTimer = undefined; }
    try { swallowerCleanupRef.current?.(); } catch { /* prior cleanup guarded */ }
    try { swallowerCleanupRef.current = cleanup; } catch { /* ref guarded */ }
    try { window.addEventListener('keydown', onRepeatKeyDown, true); } catch { /* leg guarded */ }
    try { window.addEventListener('keyup', onRepeatKeyUp, true); } catch { /* leg guarded */ }
    try { window.addEventListener('blur', cleanup); } catch { /* leg guarded */ }
  }, []);
  // Unmount cleanup for an armed swallower (listeners live on window).
  useEffect(() => () => { swallowerCleanupRef.current?.(); }, []);
  // Single verify-first activation path shared by clicks, the list's own
  // Enter/Space and DOCUMENT-level navigation: drift (field value/
  // selection/disabled, or a moved window selection) refreshes the item
  // and aborts BEFORE any close/restore, so the menu stays open with the
  // item disabled — never a silent vanish or a stale clipboard write.
  const activateMenuItem = useCallback((item: ContextMenuItem, activationKey?: string) => {
    // Top-layer gate for CLICKS (the keyboard paths gate at their call
    // sites): while a newer escape layer (a confirm/modal opened over
    // this menu) owns the top, a click dispatched on this menu's item
    // must not close/restore/run underneath it. A null token (first
    // commit, before the passive push lands) still activates.
    if (layerRef.current && !isTopEscapeLayer(layerRef.current)) return;
    // Verify-first refresh BEFORE the disabled return: the item object
    // may be stale-disabled from build time (the field/selection behind
    // the menu changed with no input/selectionchange to refresh it).
    // Refreshing first repairs the menu item state even when this
    // activation then aborts on the (stale) disabled flag — otherwise
    // the item stayed disabled-looking forever with no event to retry.
    refreshMenuForFieldDrift();
    if (item.disabled) return;
    // Live Next recheck AFTER the disabled return (round-55): a claim
    // begun meanwhile (another surface advanced first) must toast
    // instead of silently closing+returning at the claim. The refresh
    // effect above normally disables the item first (menu stays open);
    // this covers the race where activation lands before that refresh.
    // Checking it before the disabled return toasted a pending advance
    // even for an item disabled for an unrelated reason and skipped
    // the verify-first refresh repair above.
    if (item.label === 'Next wallpaper') {
      try {
        const mid = menuRef.current?.wallpaperMonitorId ?? null;
        const drawnMid = mid ? (drawnRoutingSnapshotForMonitor(useAppStore.getState(), mid).drawnMonitorId ?? mid) : null;
        if (drawnMid && isPlaybackNextPending(drawnMid)) {
          toast.error(new Error('A wallpaper advance is already in progress for this display.'), 'Next wallpaper');
          return;
        }
      } catch { /* fall through to the field checks */ }
    }
    // Verify-first for ALL field commands (Cut/Copy/Paste/Select all): the
    // field may have become disabled/readOnly/detached (or, for Select all,
    // lost selection support) behind the menu with NO input/selectionchange
    // to refresh it — refresh now (which re-disables the item, keeping the
    // menu open) and abort on the CURRENT field state instead of closing
    // the menu and letting the run() guards silently return. Value/
    // selection drift still aborts Cut/Copy (their clipboard content is
    // build-time); Paste/Select-all act on current state, so only their
    // editable-state drift blocks them. Copy from a readOnly field stays
    // allowed; Select-all on a readOnly field stays allowed.
    const fieldSnap = buildFieldSnapshotRef.current;
    const isFieldItem = !!fieldSnap && (item.label === 'Cut' || item.label === 'Copy' || item.label === 'Paste' || item.label === 'Select all');
    if (isFieldItem) {
      const drifted = refreshMenuForFieldDrift();
      const field = fieldSnap.field;
      let stateBlocked = false;
      try {
        stateBlocked = !field.isConnected || fieldIsDisabled(field) || fieldIsInert(field) || !fieldStillEditable(field)
          || ((item.label === 'Paste' || item.label === 'Cut') && field.readOnly)
          // A password flip behind the menu blocks Cut/Copy at verify time
          // too (refreshMenuForFieldDrift re-disables them, but the item
          // object being activated is the pre-refresh one and value/
          // selection drift alone does not count a type flip).
          || ((item.label === 'Cut' || item.label === 'Copy') && field.type === 'password')
          // Selection-support loss (a flip to a number/date-type control
          // behind the menu) blocks Cut/Copy at verify time too, staying
          // OPEN like the password flip above: value/selection drift
          // alone does not count a type flip whose selection API vanished.
          || ((item.label === 'Cut' || item.label === 'Copy') && !fieldSupportsSelection(field))
          || (item.label === 'Select all' && !fieldSupportsSelection(field));
      } catch { stateBlocked = true; }
      if (stateBlocked) return;
      if ((item.label === 'Cut' || item.label === 'Copy') && drifted) return;
    } else if (!fieldSnap && buildCeHostRef.current
      && (item.label === 'Cut' || item.label === 'Copy' || item.label === 'Paste' || item.label === 'Select all')) {
      // CE verify-first (round-53): the captured host must STILL be
      // the editable host (connected, contenteditable, non-inert, and
      // contentEditableHostOf(host) is still host itself) before the
      // menu closes — a host flip behind the menu keeps the menu
      // open instead of closing into a silent run() return. Cut/
      // Copy additionally abort on selection drift (their content is
      // build-time); Paste/Select-all act on current state, so only
      // the host-state leg blocks them.
      const ceHost = buildCeHostRef.current;
      const drifted = refreshMenuForFieldDrift();
      let ceBlocked = false;
      try {
        ceBlocked = !ceHost.isConnected || !elementIsContentEditable(ceHost) || elementExplicitlyNonEditable(ceHost)
          || contentEditableHostOf(ceHost) !== ceHost
          || fieldIsInert(ceHost as unknown as Editable);
      } catch { ceBlocked = true; }
      if (ceBlocked) return;
      // Verify-first on drift for ALL CE commands (round-54): a
      // drifted window selection aborts Paste/Select-all too, before
      // any close/restore — their content is NOT purely current-state
      // here, because the refresh above has just disabled them on
      // drift, and activating the stale item object must not run
      // them against the moved selection/host. (Field menus keep
      // their current-state Paste/Select-all rule above.)
      if (drifted) return;
    } else if (item.label === 'Cut' || item.label === 'Copy') {
      if (refreshMenuForFieldDrift()) return;
    }
    // Per-leg guarded activation sequence (round-50): a throwing
    // focus leg (closeAndRestore) or swallower arm (setTimeout /
    // addEventListener) must never skip the item's run() — the menu
    // command (and any toast it fires) still executes. A synchronous
    // run() throw is likewise contained (async runs already report
    // through their own catches/toasts).
    try { closeAndRestore(); } catch { /* focus leg failed: run still executes */ }
    if (activationKey) { try { armRepeatSwallower(activationKey); } catch { /* arm leg failed: run still executes */ } }
    // Promise containment (round-51): `void item.run()` let a REJECTED async
    // run escape as an unhandled rejection (not every run reports through
    // its own catch). Catch it and route through the toast path, guarded —
    // a throwing toast must not re-escape the activation sequence.
    try {
      const runResult: unknown = item.run();
      const maybePromise = runResult as { catch?: unknown } | null;
      if (maybePromise && typeof maybePromise.catch === 'function') {
        void (runResult as Promise<unknown>).catch((runErr) => {
          try { toast.error(runErr, item.label ? `Could not ${item.label.toLowerCase()}` : 'Menu action failed'); } catch { /* toast guarded */ }
        });
      }
    } catch { /* sync run throw contained */ }
  }, [closeAndRestore, refreshMenuForFieldDrift, armRepeatSwallower]);

  useEffect(() => {
    const onContextMenu = (event: MouseEvent) => {
      event.preventDefault();
      // Capture the opener from where the click landed: a mouse right-click may not
      // focus the target first (WKWebView), so activeElement alone misses it. Walk the
      // composed path to the nearest focusable/control ancestor, else fall back.
      const pathEl = event.composedPath?.().find((n): n is Element => n instanceof Element);
      const targetEl = pathEl ?? (event.target instanceof Element ? event.target : null);
      // Keyboard-invoked context menus (Menu key / Shift+F10) carry
      // clientX/clientY 0,0 (or invalid values): anchor those to the
      // captured opener's rect instead of opening at the top-left corner.
      const anchoredCoords = (anchorEl: HTMLElement | null): { x: number; y: number; keyboardInvoked: boolean } => {
        let x = event.clientX;
        let y = event.clientY;
        const invalid = !Number.isFinite(x) || !Number.isFinite(y) || (x === 0 && y === 0);
        if (!invalid) return { x, y, keyboardInvoked: false };
        try {
          const rect = anchorEl?.getBoundingClientRect?.();
          if (rect && Number.isFinite(rect.left) && Number.isFinite(rect.top)) { x = rect.left; y = rect.top; }
        } catch { /* keep the raw coords */ }
        return { x, y, keyboardInvoked: true };
      };
      // A right-click INSIDE the already-open menu: keep the open menu and
      // its items exactly as they are (rebuilding from the menu's own
      // target would make the field entries vanish and turn selection
      // Copy into a copy of the menu label). Only reposition it.
      if (listRef.current && targetEl && listRef.current.contains(targetEl)) {
        const anchor = anchoredCoords(openerRef.current);
        setMenu((prev) => (prev ? { ...prev, x: anchor.x, y: anchor.y } : prev));
        return;
      }
      // Skip disabled controls while walking to the opener: a disabled
      // button's focus() is a no-op, so restoring to it would strand
      // focus on <body> — continue the walk above it (then the active
      // element, itself only if enabled).
      let fromTarget: HTMLElement | null = null;
      let searchFrom: Element | null = targetEl;
      while (searchFrom) {
        const candidate = searchFrom.closest?.('button, input, textarea, select, a[href], [tabindex], [contenteditable]') as HTMLElement | null | undefined;
        if (!candidate) break;
        // Guarded disabled read (round-52): a throwing getter reads
        // as disabled (skip this candidate, keep walking) instead of
        // escaping the contextmenu handler.
        let candidateDisabled = true;
        try { candidateDisabled = (candidate as HTMLButtonElement).disabled === true; } catch { candidateDisabled = true; }
        // [contenteditable] leg (round-56): a CE host is focusable, so
        // the walk stops at it as the opener — but an explicit
        // contenteditable=false island is not focusable and must skip
        // like a disabled control instead of stranding the restore.
        try { if (!candidateDisabled && elementExplicitlyNonEditable(candidate)) candidateDisabled = true; } catch { candidateDisabled = true; }
        if (!candidateDisabled) { fromTarget = candidate; break; }
        searchFrom = candidate.parentElement;
      }
      // A right-click lands inside the already-open menu (its own <ul> is the
      // nearest [tabindex] ancestor): never capture the menu subtree as opener,
      // or restoring focus would target the unmounting menu. Keep the old opener.
      const inOwnMenu = !!fromTarget && !!listRef.current?.contains(fromTarget);
      const activeEl = document.activeElement instanceof HTMLElement ? document.activeElement : null;
      // <body>/<html> as the captured opener counts as NONE: focusing
      // <body> "succeeds" (activeElement === opener) while stranding
      // focus there — closeAndRestore must fall through to the heading.
      const usableFromTarget = fromTarget && fromTarget !== document.body && fromTarget !== document.documentElement ? fromTarget : null;
      // The open menu <ul> itself (or a descendant) is NEVER an opener:
      // reopening via contextmenu on a non-focusable target while the
      // list holds focus would otherwise capture the unmounting list and
      // strand focus on <body> at closeAndRestore.
      const activeInOwnMenu = !!activeEl && !!listRef.current && listRef.current.contains(activeEl);
      // Guarded disabled read (round-52): a throwing getter makes the
      // active element unusable as an opener instead of escaping.
      const activeDisabled = ((): boolean => {
        if (!activeEl) return true;
        try { return (activeEl as HTMLButtonElement).disabled === true; } catch { return true; }
      })();
      const usableActive = activeEl && activeEl !== document.body && activeEl !== document.documentElement
        && !activeInOwnMenu
        && !activeDisabled ? activeEl : null;
      // Keep the previous opener when the only capture would be the open
      // menu itself (inOwnMenu, or the list holding focus on a reopen
      // over a non-focusable target): excluding the menu from capture
      // must not erase the restore target either.
      openerRef.current = inOwnMenu || (activeInOwnMenu && !usableFromTarget)
        ? openerRef.current
        : usableFromTarget ?? usableActive;
      const s = ((): ReturnType<typeof useAppStore.getState> => {
        try { return useAppStore.getState(); }
        catch { return { monitors: [], selectedMonitorId: undefined } as unknown as ReturnType<typeof useAppStore.getState>; }
      })();
      const monitor = ((): ReturnType<typeof useAppStore.getState>['monitors'][number] | undefined => {
        try {
          const monitorsRaw: unknown = s.monitors;
          if (!Array.isArray(monitorsRaw)) return undefined;
          // Selected ?? primary ?? first (live-refresh parity): a stale
          // selected id must not build Next against the first monitor
          // when a primary exists.
          const bySelected = monitorsRaw.find((m) => { try { return !!m && s.selectedMonitorId != null && m.monitorId === s.selectedMonitorId; } catch { return false; } });
          if (bySelected) return bySelected;
          const byPrimary = monitorsRaw.find((m) => { try { return !!m?.isPrimary; } catch { return false; } });
          return byPrimary ?? monitorsRaw[0];
        } catch { return undefined; }
      })();
      const buildMonitorId = ((): string | null => { try { return monitor?.monitorId ?? null; } catch { return null; } })();
      // Drawn-keyed kind/pending at build (PlaybackBar parity): resolve
      // the drawn entry for the build carrier (strong-evidence span
      // source when spanning) and read ITS source kind + claim key.
      const drawnBuildId = ((): string | null => {
        try {
          if (!buildMonitorId) return null;
          return drawnRoutingSnapshotForMonitor(s, buildMonitorId).drawnMonitorId ?? buildMonitorId;
        } catch { return buildMonitorId; }
      })();
      const drawnBuildMonitor = ((): ReturnType<typeof useAppStore.getState>['monitors'][number] | undefined => {
        try {
          if (!drawnBuildId || !Array.isArray(s.monitors)) return undefined;
          return s.monitors.find((m) => { try { return !!m && m.monitorId === drawnBuildId; } catch { return false; } });
        } catch { return undefined; }
      })();
      const kind = ((): unknown => { try { return drawnBuildMonitor?.activeSource?.kind; } catch { return undefined; } })();
      const paused = ((): boolean => {
        try {
          const monitorsRaw: unknown = s.monitors;
          return Array.isArray(monitorsRaw) && monitorsRaw.length > 0
            && monitorsRaw.every((m) => { try { return !!m?.userPaused; } catch { return false; } });
        } catch { return false; }
      })();
      // Entry target via composedPath retarget (round-54): event.target
      // is retargeted to the shadow host for shadow-internal targets —
      // the composed path's first element is the real (deep) target
      // the opener walk above already resolved, so field/CE detection
      // sees the actual editable instead of its host.
      const entryTarget: EventTarget | null = targetEl ?? event.target;
      const items = contextMenuItems(entryTarget, {
        // Disabled while a shared Next advance is already in flight for
        // this monitor (another surface owns it): choosing it would
        // silently no-op at the claim instead of advancing.
        canNext: !!buildMonitorId && (kind === 'photo_api' || kind === 'playlist') && !isPlaybackNextPending(drawnBuildId ?? buildMonitorId),
        // Live-monitor runner (see buildNextRun): resolves the monitor
        // from menu state at call time, so a monitor re-derived by the
        // refresh after a null build still advances instead of silently
        // returning on the captured null.
        next: buildNextRun(buildMonitorId),
        paused,
        togglePause: () => {
          // Live paused read: the build-time `paused` is frozen, so a
          // flip while the menu was open would re-set the same value.
          try {
            const live = useAppStore.getState();
            const pausedLive = Array.isArray(live.monitors) && live.monitors.length > 0
              && live.monitors.every((m) => { try { return !!m?.userPaused; } catch { return false; } });
            Promise.resolve(live.setPlaybackPaused(!pausedLive)).catch((err) => toast.error(err, 'Could not change playback'));
          } catch (err) { toast.error(err, 'Could not change playback'); }
        },
        openSettings: onOpenSettings,
      });
      const buildField = editableTarget(entryTarget);
      if (buildField) {
        // Null sentinel on a throwing value getter (round-52): ''
        // would pose as the build value and make every later read
        // drift (or a real '' match a throwing field).
        let snapValue: string | null = null;
        try {
          const v: unknown = buildField.value;
          snapValue = typeof v === 'string' ? v : null;
        } catch { snapValue = null; }
        let snapStart: number | null = null;
        let snapEnd: number | null = null;
        try {
          if (buildField.selectionStart !== null && buildField.selectionEnd !== null) {
            snapStart = buildField.selectionStart;
            snapEnd = buildField.selectionEnd;
          }
        } catch { snapStart = null; snapEnd = null; }
        buildFieldSnapshotRef.current = { field: buildField, value: snapValue, start: snapStart, end: snapEnd };
        buildSelectionSnapshotRef.current = null;
        buildCeHostRef.current = null;
      } else {
        buildFieldSnapshotRef.current = null;
        const selSnap = snapshotWindowSelection();
        // CE build (round-53): snapshot the host (and the selection
        // even when empty) so activateMenuItem can verify-first —
        // a caret/selection drift or a host flip behind the menu
        // aborts BEFORE close, not silently inside run() after it.
        const ceHostAtBuild = contentEditableHostOf(entryTarget);
        buildCeHostRef.current = ceHostAtBuild;
        buildSelectionSnapshotRef.current = selSnap && (selSnap.text || ceHostAtBuild) ? selSnap : null;
      }
      setHighlight(-1);
      setKeyboardActive(false);
      menuClosingRef.current = false;
      menuInstanceSeqRef.current += 1;
      const anchor = anchoredCoords(openerRef.current ?? (targetEl instanceof HTMLElement ? targetEl : null));
      setMenu({ x: anchor.x, y: anchor.y, items, instance: menuInstanceSeqRef.current, keyboardInvoked: anchor.keyboardInvoked, wallpaperMonitorId: buildMonitorId });
    };
    document.addEventListener('contextmenu', onContextMenu);
    return () => document.removeEventListener('contextmenu', onContextMenu);
  }, [onOpenSettings, buildNextRun]);

  // Keep the menu inside the window.
  useLayoutEffect(() => {
    const list = listRef.current;
    if (!menu || !list) return;
    const rect = list.getBoundingClientRect();
    const x = Math.min(menu.x, window.innerWidth - rect.width - 4);
    const y = Math.min(menu.y, window.innerHeight - rect.height - 4);
    list.style.left = `${Math.max(4, x)}px`;
    list.style.top = `${Math.max(4, y)}px`;
    // No list.focus() for MOUSE opens: moving focus off the opener blurs
    // its field, firing blur-commits (e.g. a PageJump draft commits on a
    // right-click). Focus stays on the opener and navigation keys are
    // handled document-wide below (plus the ul's own handler inside the
    // list), with aria-activedescendant tracking the highlight. Only a
    // KEYBOARD-invoked open (0,0/invalid coords) moves focus to the list.
    if (menu.keyboardInvoked) {
      // Editable openers keep focus too (document handler covers nav): focusing
      // the list would blur-commit the field behind the menu.
      const opener = openerRef.current;
      const activeEl = document.activeElement instanceof HTMLElement ? document.activeElement : null;
      // Guarded editable reads (round-52): a throwing isContentEditable
      // (or editableTarget type) getter reads as not-editable here
      // instead of escaping the layout effect.
      const openerIsEditable = ((): boolean => {
        try { return opener !== null && (editableTarget(opener) !== null || elementIsContentEditable(opener) || contentEditableHostOf(opener) !== null); } catch { return false; }
      })();
      // Active-element leg (round-56): CE counts too, via the same
      // helpers — the opener leg alone missed a keyboard open whose
      // focus sat in a CE host the walk resolved to another opener,
      // and list.focus() would blur-commit the field behind the menu.
      const editableOpener = openerIsEditable
        || (activeEl !== null && ((): boolean => { try { return editableTarget(activeEl) !== null || elementIsContentEditable(activeEl) || contentEditableHostOf(activeEl) !== null; } catch { return false; } })());
      // Focus-steal gate: this layout effect re-runs on EVERY menu-state
      // change (refresh flips included). If a newer escape layer (a
      // confirm/modal opened over the menu) now owns the top, refocusing
      // the list would yank focus out from under it — only steal focus
      // while this menu is still the top layer. A null token (first
      // commit, before the passive push lands) still focuses.
      const menuToken = layerRef.current;
      // Guarded focus (round-52): a throwing list.focus() must not
      // escape the layout effect.
      if (!editableOpener && (!menuToken || isTopEscapeLayer(menuToken))) {
        try { list.focus(); } catch { /* focus guarded */ }
      }
    }
  }, [menu]);

  const menuInstance = menu?.instance ?? null;
  useEffect(() => {
    if (menuInstance === null) return;
    const onPointer = (event: PointerEvent) => {
      if (!listRef.current?.contains(event.target as Node)) close();
    };
    // Escape is layer-ordered via the shared escape stack (modals, dropdowns,
    // color pickers): this menu closes on Escape only while it is the top
    // layer, whatever the capture registration order is. Tab still always
    // closes+restores (focus is leaving the menu either way).
    const layer = pushEscapeLayer(listRef.current);
    layerRef.current = layer;
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        if (!isTopEscapeLayer(layer)) return;
        event.preventDefault();
        event.stopPropagation();
        // One Escape closes only the top layer: same-node capture listeners
        // (e.g. an open dropdown's) must not also fire for this keypress.
        event.stopImmediatePropagation();
        closeAndRestore();
      } else if (event.key === 'Tab') {
        // Tab is layer-gated like Escape: while a newer layer owns the
        // keyboard, this menu must not close/restore focus underneath it.
        if (!isTopEscapeLayer(layer)) return;
        event.preventDefault();
        closeAndRestore();
      }
    };
    // Navigation/activation for keys landing OUTSIDE the list (focus stays
    // on the opener now — see the layout effect): the ul's own React
    // handler below owns events inside the list, so this handler stands
    // down there to avoid handling one press twice. Layer-gated like the
    // ul handler.
    const onNavKey = (event: KeyboardEvent) => {
      const key = event.key;
      const isNav = key === 'ArrowDown' || key === 'ArrowUp' || key === 'Home' || key === 'End';
      const isActivation = key === 'Enter' || key === ' ' || key === 'Spacebar';
      if (!isNav && !isActivation) return;
      // Modified / IME-composing presses belong to the opener field.
      if (event.ctrlKey || event.metaKey || event.altKey || event.isComposing) return;
      if (!isTopEscapeLayer(layer)) return;
      const target = event.target;
      if (target instanceof Node && listRef.current?.contains(target)) return;
      const currentMenu = menuRef.current;
      if (!currentMenu) return;
      if (isActivation) {
        // Space/Enter preventDefault ONLY when a highlighted item exists
        // (highlight>=0 with a live item) or the target is not an
        // editable field: with no highlight over an editable opener,
        // the press belongs to the field (typing a space, submitting /
        // newlining) and must pass through untouched instead of being
        // swallowed by a menu that would not act on it anyway.
        let targetIsEditable = false;
        try {
          targetIsEditable = editableTarget(target) !== null
            || (target instanceof HTMLElement && target.isContentEditable);
        } catch { targetIsEditable = false; }
        const highlightedItem = highlightRef.current >= 0 ? currentMenu.items[highlightRef.current] : undefined;
        if (!highlightedItem && targetIsEditable) return;
      }
      event.preventDefault();
      event.stopPropagation();
      if (isActivation) {
        if (event.repeat) return;
        const item = currentMenu.items[highlightRef.current];
        // Same verify-first path as a click (activateMenuItem): drift
        // refreshes + aborts with the menu OPEN, never close-then-run.
        if (item) activateMenuItem(item, key);
        return;
      }
      setKeyboardActive(true);
      const enabledNow = currentMenu.items.map((it, i) => (it.disabled ? -1 : i)).filter((i) => i >= 0);
      if (enabledNow.length === 0) return;
      if (key === 'Home') { setHighlight(enabledNow[0]); return; }
      if (key === 'End') { setHighlight(enabledNow[enabledNow.length - 1]); return; }
      const at = enabledNow.indexOf(highlightRef.current);
      const step = key === 'ArrowDown' ? 1 : -1;
      setHighlight(at < 0 ? enabledNow[step === 1 ? 0 : enabledNow.length - 1]
        : enabledNow[(at + step + enabledNow.length) % enabledNow.length]);
    };
    const capturedSnap = buildFieldSnapshotRef.current;
    const capturedSelSnap = buildSelectionSnapshotRef.current;
    const capturedCeHost = buildCeHostRef.current;
    // Generation token for the CE-host cleanup below (round-55): the
    // menu-instance sequence at capture. A reopen on the SAME host
    // element bumps the sequence before its effect runs, so identity
    // alone (=== capturedCeHost) would let this instance's cleanup
    // null the NEW build's host ref — the token distinguishes them.
    const capturedCeInstance = menuInstanceSeqRef.current;
    const onFieldDriftEvent = () => { refreshMenuForFieldDrift(); };
    document.addEventListener('input', onFieldDriftEvent, true);
    document.addEventListener('selectionchange', onFieldDriftEvent);
    window.addEventListener('pointerdown', onPointer, true);
    window.addEventListener('keydown', onKey, true);
    document.addEventListener('keydown', onNavKey, true);
    window.addEventListener('blur', close);
    // Resize/scroll closes go through closeAndRestore like Escape/Tab: a
    // keyboard-invoked menu holds list focus, and a plain close() unmount
    // would strand focus on <body> instead of returning it to the opener.
    // Scrolls that do NOT move the anchor are exempt: the menu's own
    // overflow scroll (target inside the list) and the opener field's
    // caret scroll (target is / is inside the opener field — the menu is
    // anchored to the field's position, which a caret scroll inside it
    // does not detach). Only scrolls that move the anchor (window/document
    // scroll and other scroll containers) dismiss.
    const onScrollDismiss = (event: Event) => {
      try {
        const target = event.target;
        const list = listRef.current;
        if (list && (target === list || (target instanceof Node && list.contains(target)))) return;
        const opener = openerRef.current;
        if (opener && opener !== document.body && opener !== document.documentElement) {
          // Exactly the opener field itself (its caret scroll): a scroll
          // on any OTHER element — even inside the opener's subtree —
          // moves the anchor and dismisses below.
          if (target === opener) return;
          try {
            const path = typeof event.composedPath === 'function' ? event.composedPath() : [];
            if (list && path.includes(list)) return;
          } catch { /* target checks above stand */ }
        }
      } catch { /* fall through to dismissal */ }
      // Layer-gated like Escape/Tab: while a newer layer (a confirm over
      // the menu) owns the top, a scroll/resize must not close+restore
      // this menu underneath it.
      if (!isTopEscapeLayer(layer)) return;
      closeAndRestore();
    };
    const onResizeDismiss = () => {
      if (!isTopEscapeLayer(layer)) return;
      closeAndRestore();
    };
    window.addEventListener('resize', onResizeDismiss);
    document.addEventListener('scroll', onScrollDismiss, true);
    return () => {
      popEscapeLayer(layer);
      if (layerRef.current === layer) layerRef.current = null;
      document.removeEventListener('input', onFieldDriftEvent, true);
      document.removeEventListener('selectionchange', onFieldDriftEvent);
      if (buildFieldSnapshotRef.current === capturedSnap) buildFieldSnapshotRef.current = null;
      if (buildSelectionSnapshotRef.current === capturedSelSnap) buildSelectionSnapshotRef.current = null;
      if (buildCeHostRef.current === capturedCeHost && menuInstanceSeqRef.current === capturedCeInstance) buildCeHostRef.current = null;
      window.removeEventListener('pointerdown', onPointer, true);
      window.removeEventListener('keydown', onKey, true);
      document.removeEventListener('keydown', onNavKey, true);
      window.removeEventListener('blur', close);
      window.removeEventListener('resize', onResizeDismiss);
      document.removeEventListener('scroll', onScrollDismiss, true);
    };
  }, [menuInstance, close, closeAndRestore, armRepeatSwallower, refreshMenuForFieldDrift, activateMenuItem]);

  if (!menu) return null;
  const enabled = menu.items.map((item, i) => (item.disabled ? -1 : i)).filter((i) => i >= 0);
  // Clicks and in-list Enter/Space share the document-nav verify-first
  // path (activateMenuItem above): drift aborts before close/restore.
  const run = activateMenuItem;
  const onKeyDown = (event: React.KeyboardEvent) => {
    // Every key this handler acts on is escape-layer-gated: while a newer
    // layer owns the keyboard, Arrow/Home/End navigation and Enter/Space
    // activation must not move/close this menu underneath it either (the
    // capture handler already stood down for Escape/Tab).
    if (layerRef.current && !isTopEscapeLayer(layerRef.current)) return;
    if (event.key === 'Escape' || event.key === 'Tab') {
      event.preventDefault(); closeAndRestore(); return;
    }
    // Modified / IME-composing presses are not menu navigation/activation.
    if (event.ctrlKey || event.metaKey || event.altKey || event.nativeEvent.isComposing) return;
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp' || event.key === 'Home' || event.key === 'End') {
      event.preventDefault();
      setKeyboardActive(true);
      if (enabled.length === 0) return;
      if (event.key === 'Home') { setHighlight(enabled[0]); return; }
      if (event.key === 'End') { setHighlight(enabled[enabled.length - 1]); return; }
      const at = enabled.indexOf(highlight);
      const step = event.key === 'ArrowDown' ? 1 : -1;
      // From no highlight, Down starts at the first item and Up at the last.
      setHighlight(at < 0 ? enabled[step === 1 ? 0 : enabled.length - 1]
        : enabled[(at + step + enabled.length) % enabled.length]);
    }
    // Enter/Space are activation keys whether or not anything is
    // highlighted: always preventDefault (a no-highlight Space otherwise
    // scrolls the focused <ul>, and the capture scroll listener closes
    // the menu); only a highlighted item actually runs.
    if (event.key === 'Enter' || event.key === ' ' || event.key === 'Spacebar') {
      event.preventDefault();
      // Held-key auto-repeat must not re-activate: the first press already
      // ran and closed+restored focus to the opener, so a repeat landing
      // there would activate the opener (double action).
      if (event.repeat) return;
      if (highlight >= 0) run(menu.items[highlight], event.key);
    }
  };
  // A REAL pointer move ends keyboard ownership AND syncs the highlight to
  // the row being entered: clearing the flag alone left the keyboard row
  // highlighted, so the following mouseenter (same batch, stale closure)
  // was ignored and Enter ran the keyboard row instead of the hovered one.
  const syncHighlightFromPointer = (event: React.PointerEvent | React.MouseEvent) => {
    setKeyboardActive(false);
    const row = (event.target as Element | null)?.closest?.('li[data-menu-index]');
    if (!row) return;
    const idx = Number(row.getAttribute('data-menu-index'));
    if (!Number.isInteger(idx) || idx < 0 || idx >= menu.items.length) return;
    setHighlight(menu.items[idx].disabled ? -1 : idx);
  };
  return (
    <ul ref={listRef} role="menu" aria-label="Context menu" tabIndex={-1} className="dropdown-menu context-menu"
      aria-activedescendant={highlight >= 0 ? `context-menu-item-${highlight}` : undefined}
      data-keyboard-active={keyboardActive || undefined}
      onPointerMove={syncHighlightFromPointer} onMouseMove={syncHighlightFromPointer}
      onMouseDown={(event) => event.preventDefault()}
      style={{ left: menu.x, top: menu.y }} onKeyDown={onKeyDown}>
      {menu.items.map((item, i) => (
        <React.Fragment key={item.label}>
          {/* Text editing above, wallpaper controls below. */}
          {item.label === 'Next wallpaper' && i > 0 && <li role="separator" className="context-menu-separator" onMouseDown={(event) => event.preventDefault()} />}
          <li id={`context-menu-item-${i}`} data-menu-index={i} role="menuitem" aria-disabled={item.disabled || undefined}
            className={`${i === highlight ? 'is-highlighted' : ''}${item.disabled ? ' is-disabled' : ''}`}
            onMouseEnter={() => { if (!keyboardActive) setHighlight(item.disabled ? -1 : i); }}
            onMouseDown={(event) => event.preventDefault()}
            onClick={(event) => { if (event.button !== 0) return; run(item); }}>
            <span className="context-menu-label">{item.icon}{item.label}</span>
          </li>
        </React.Fragment>
      ))}
    </ul>
  );
};
