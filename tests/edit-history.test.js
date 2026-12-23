import test from 'node:test';
import assert from 'node:assert/strict';
import { editHistoryCommand, isEditableTarget, installEditHistory } from '../src/lib/editHistory.js';

const key = (overrides = {}) => ({
  key: 'z',
  code: 'KeyZ',
  ctrlKey: true,
  metaKey: false,
  altKey: false,
  shiftKey: false,
  isComposing: false,
  defaultPrevented: false,
  ...overrides,
});

test('Ctrl+Z undoes and Ctrl+Shift+Z / Ctrl+Y redo, including Cyrillic layout', () => {
  assert.equal(editHistoryCommand(key()), 'undo');
  assert.equal(editHistoryCommand(key({ shiftKey: true })), 'redo');
  assert.equal(editHistoryCommand(key({ key: 'y', code: 'KeyY' })), 'redo');
  assert.equal(editHistoryCommand(key({ key: 'я', code: 'KeyZ' })), 'undo');
  assert.equal(editHistoryCommand(key({ key: 'я', code: 'KeyZ', shiftKey: true })), 'redo');
  assert.equal(editHistoryCommand(key({ key: 'н', code: 'KeyY' })), 'redo');
});

test('logical letter wins on other layouts; punctuation on KeyZ is not undo', () => {
  // AZERTY/QWERTZ: физическая клавиша W, но буква z.
  assert.equal(editHistoryCommand(key({ key: 'z', code: 'KeyW' })), 'undo');
  // Dvorak: на месте Z стоит «;» — это не Ctrl+Z.
  assert.equal(editHistoryCommand(key({ key: ';', code: 'KeyZ' })), null);
  assert.equal(editHistoryCommand(key({ altKey: true })), null);
  assert.equal(editHistoryCommand(key({ ctrlKey: false })), null);
  assert.equal(editHistoryCommand(key({ defaultPrevented: true })), null);
  assert.equal(editHistoryCommand(key({ isComposing: true })), null);
  assert.equal(editHistoryCommand(key({ key: 'y', code: 'KeyY', shiftKey: true })), null);
});

test('only editable text fields are handled', () => {
  assert.equal(isEditableTarget({ nodeType: 1, tagName: 'TEXTAREA', disabled: false, readOnly: false }), true);
  assert.equal(isEditableTarget({ nodeType: 1, tagName: 'TEXTAREA', disabled: false, readOnly: true }), false);
  assert.equal(isEditableTarget({ nodeType: 1, tagName: 'INPUT', type: 'text', disabled: false, readOnly: false }), true);
  assert.equal(isEditableTarget({ nodeType: 1, tagName: 'INPUT', type: 'checkbox', disabled: false, readOnly: false }), false);
  assert.equal(isEditableTarget({ nodeType: 1, tagName: 'INPUT', type: 'email', disabled: true, readOnly: false }), false);
  assert.equal(isEditableTarget({ nodeType: 1, tagName: 'DIV', isContentEditable: true }), true);
  assert.equal(isEditableTarget({ nodeType: 1, tagName: 'DIV', isContentEditable: false }), false);
  assert.equal(isEditableTarget(null), false);
});

test('installer calls execCommand only for editable fields and consumes the key', () => {
  const listeners = new Map();
  const calls = [];
  const win = {
    addEventListener: (name, fn) => listeners.set(name, fn),
    removeEventListener: (name) => listeners.delete(name),
  };
  const doc = { execCommand: (command) => (calls.push(command), true) };
  const stop = installEditHistory({ win, doc });
  let prevented = false;
  listeners.get('keydown')({
    ...key(),
    target: { nodeType: 1, tagName: 'DIV', isContentEditable: true },
    preventDefault: () => (prevented = true),
  });
  assert.deepEqual(calls, ['undo']);
  assert.equal(prevented, true);

  listeners.get('keydown')({
    ...key({ key: 'y', code: 'KeyY', ctrlKey: false }),
    target: { nodeType: 1, tagName: 'INPUT', type: 'text', disabled: false, readOnly: false },
    preventDefault: () => assert.fail('без Ctrl не должны перехватывать'),
  });
  assert.deepEqual(calls, ['undo']);
  stop();
  assert.equal(listeners.has('keydown'), false);
});
