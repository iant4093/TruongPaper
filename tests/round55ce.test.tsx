// @vitest-environment jsdom
// tests/round55ce.test.tsx — round-55 #95 CE rendered-menu twins:
// mutation-during-await through the RENDERED menu (the round-54 cut/paste
// legs ran the items directly; these drive the real ContextMenu UI).
import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { ContextMenu } from '../src/components/ContextMenu';
import { useAppStore } from '../src/store/useAppStore';

const initialStoreState = useAppStore.getState();

afterEach(() => {
  cleanup();
  window.getSelection()?.removeAllRanges();
  Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: vi.fn(async () => {}), readText: vi.fn(async () => '') } });
  useAppStore.setState(initialStoreState, true);
});

const setClipboard = (value: unknown) => Object.defineProperty(navigator, 'clipboard', { configurable: true, value });
const selectRange = (node: Node, start: number, end: number) => {
  const range = document.createRange();
  range.setStart(node, start);
  range.setEnd(node, end);
  window.getSelection()?.removeAllRanges();
  window.getSelection()?.addRange(range);
  return range;
};
const makeHost = (text: string) => {
  const host = document.createElement('div');
  host.setAttribute('contenteditable', 'true');
  const mid = document.createElement('div');
  const span = document.createElement('span');
  span.textContent = text;
  mid.appendChild(span);
  host.appendChild(mid);
  document.body.appendChild(host);
  return { host, span, textNode: span.firstChild! };
};

describe('round-55 #95 ContextMenu CE rendered-menu mutation-during-await twins', () => {
  it('round-55 #95 CE RENDERED cut mutation-during-await: selection moved to a DIFFERENT range holding the SAME text during the gated clipboard write aborts the cut through the rendered menu — neither occurrence is deleted and no input fires', async () => {
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
    const writeText = vi.fn(async () => { await writeGate; });
    setClipboard({ writeText, readText: vi.fn(async () => '') });
    const { host, span, textNode } = makeHost('hello brave hello world');
    const onInput = vi.fn();
    host.addEventListener('input', onInput);
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    try {
      selectRange(textNode, 0, 5); // first 'hello'
      await act(async () => { fireEvent.contextMenu(span); });
      expect(screen.getByRole('menu')).toBeTruthy();
      // Opening the menu collapses the live caret to the host focus; restore
      // the exact build-snapshot range so activation is undrifted at click.
      selectRange(textNode, 0, 5);
      // The live selectionchange refresh may transiently disable the item
      // from the collapse before the re-selection refresh lands — wait for
      // the item to be enabled again before clicking.
      await waitFor(() => expect(screen.getByRole('menuitem', { name: 'Cut' }).className).not.toContain('is-disabled'));
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Cut' })); });
      await waitFor(() => expect(writeText).toHaveBeenCalledWith('hello'));
      // Drift during the write await: move to the SECOND 'hello'.
      selectRange(textNode, 12, 17);
      await act(async () => { releaseWrite(); });
      await act(async () => {});
      await act(async () => {});
      expect(host.textContent).toBe('hello brave hello world'); // neither occurrence deleted
      expect(onInput).not.toHaveBeenCalled();
    } finally {
      host.removeEventListener('input', onInput);
      host.remove();
    }
  });

  it('round-55 #95 CE RENDERED copy mutation-during-await: selection moved during the gated clipboard write does NOT abort or retarget the copy — the clipboard receives the build-snapshot text exactly once and the host text is untouched (copy is read-only, so no range-identity recheck gates it)', async () => {
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
    const writeText = vi.fn(async () => { await writeGate; });
    setClipboard({ writeText, readText: vi.fn(async () => '') });
    const { host, span, textNode } = makeHost('hello brave hello world');
    const onInput = vi.fn();
    host.addEventListener('input', onInput);
    render(<ContextMenu onOpenSettings={vi.fn()} />);
    try {
      selectRange(textNode, 0, 5);
      await act(async () => { fireEvent.contextMenu(span); });
      expect(screen.getByRole('menu')).toBeTruthy();
      selectRange(textNode, 0, 5); // exact build-snapshot range (undrifted at click)
      await waitFor(() => expect(screen.getByRole('menuitem', { name: 'Copy' }).className).not.toContain('is-disabled'));
      await act(async () => { fireEvent.click(screen.getByRole('menuitem', { name: 'Copy' })); });
      await waitFor(() => expect(writeText).toHaveBeenCalledTimes(1));
      selectRange(textNode, 12, 17); // drift during the await
      await act(async () => { releaseWrite(); });
      await act(async () => {});
      await act(async () => {});
      expect(writeText).toHaveBeenCalledTimes(1);
      expect(writeText).toHaveBeenCalledWith('hello'); // snapshot text, never the drifted range's
      expect(host.textContent).toBe('hello brave hello world');
      expect(onInput).not.toHaveBeenCalled();
    } finally {
      host.removeEventListener('input', onInput);
      host.remove();
    }
  });
});
