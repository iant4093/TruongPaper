// tests/propertyInspector.test.ts
import { describe, expect, it } from 'vitest';
import {
  evaluatePropertyCondition,
  hexToWeColor,
  markdownPlainText,
  propertyBoolValue,
  resolveLocalizedText,
  weColorToHex,
} from '../src/components/PropertyInspector';
import { parseImportLink } from '../src/lib/importLinks';
import type { ProjectJsonSchema } from '../src/types/ipc';

describe('Wallpaper Engine Color Conversion (weColorToHex & hexToWeColor)', () => {
  it('converts normalized 0..1 float strings to 6-digit hex', () => {
    expect(weColorToHex('0.14902 0.45098 0.85098')).toBe('#2673d9');
    expect(weColorToHex('1 0 0')).toBe('#ff0000');
    expect(weColorToHex('0 0 0')).toBe('#000000');
  });

  it('supports legacy 0..255 integer strings and passthrough hex', () => {
    expect(weColorToHex('38 115 217')).toBe('#2673d9');
    expect(weColorToHex('#38bdf8')).toBe('#38bdf8');
    expect(weColorToHex(undefined)).toBe('#ffffff');
  });

  it('converts 6-digit hex back to normalized float strings', () => {
    expect(hexToWeColor('#2673d9')).toBe('0.14902 0.45098 0.85098');
    expect(weColorToHex(hexToWeColor('#38bdf8'))).toBe('#38bdf8');
  });
});

describe('Safe Tokenized Condition Evaluator (evaluatePropertyCondition)', () => {
  const values = {
    enable_rain: true,
    weather_mode: 2,
    rain_intensity: 0.75,
    disable_particles: false,
    preset_name: 'cyberpunk',
  };

  it('returns true for empty or undefined conditions', () => {
    expect(evaluatePropertyCondition(undefined, values)).toBe(true);
    expect(evaluatePropertyCondition('   ', values)).toBe(true);
  });

  it('fails open (true, no throw) for non-string conditions from malformed project.json', () => {
    for (const condition of [42, 0, true, false, null, undefined, {}, [], ['enable_rain.value']]) {
      expect(() => evaluatePropertyCondition(condition as unknown as string, values)).not.toThrow();
      expect(evaluatePropertyCondition(condition as unknown as string, values)).toBe(true);
    }
  });

  it('round-43 #95: astral ID_Start names tokenize as ONE identifier (code-point aware, not surrogate-split)', () => {
    // U+20000 (CJK ext B) is an astral ID_Start code point: a
    // UTF-16-unit tokenizer reads two lone surrogates and lex-errors
    // (fail-open true for BOTH polarities). The negated leg is the
    // distinguisher.
    const astralStart = '\u{20000}mode';
    const astralContinue = `a\u{20000}`;
    const vals = { [astralStart]: true, [astralContinue]: false };
    expect(evaluatePropertyCondition(`${astralStart}.value`, vals)).toBe(true);
    expect(evaluatePropertyCondition(`!${astralStart}.value`, vals)).toBe(false);
    expect(evaluatePropertyCondition(`${astralContinue}.value`, vals)).toBe(false);
    expect(evaluatePropertyCondition(`!${astralContinue}.value`, vals)).toBe(true);
    // Equality form with the astral name on the left.
    expect(evaluatePropertyCondition(`${astralStart}.value == true`, vals)).toBe(true);
    expect(evaluatePropertyCondition(`${astralStart}.value == false`, vals)).toBe(false);
  });

  it('round-43 #95: ID_Continue-ONLY digit-led names (combining mark / ZWJ / ZWNJ after the digit) tokenize as one digit-led identifier, .value suffix included', () => {
    // `3\u0301x`, `3\u200Dmode`, `3\u200Cx`: the char after the digit
    // is ID_Continue-only (not ID_Start), so the `\d+${start}` branch
    // misses them — the third word alternative must own them (with
    // their `.value` suffix) instead of lex-erroring. Negated legs
    // distinguish a real evaluation from fail-open.
    const combining = '3\u0301x';
    const zwj = '3\u200Dmode';
    const zwnj = '3\u200Cx';
    const vals = { [combining]: true, [zwj]: false, [zwnj]: true };
    expect(evaluatePropertyCondition(`${combining}.value`, vals)).toBe(true);
    expect(evaluatePropertyCondition(`!${combining}.value`, vals)).toBe(false);
    expect(evaluatePropertyCondition(`${zwj}.value`, vals)).toBe(false);
    expect(evaluatePropertyCondition(`!${zwj}.value`, vals)).toBe(true);
    expect(evaluatePropertyCondition(`${zwnj}.value`, vals)).toBe(true);
    expect(evaluatePropertyCondition(`!${zwnj}.value`, vals)).toBe(false);
    // Compound form proves the token boundary is the whole name.
    expect(evaluatePropertyCondition(`${combining}.value && ${zwnj}.value && !${zwj}.value`, vals)).toBe(true);
    expect(evaluatePropertyCondition(`${combining}.value == true`, vals)).toBe(true);
  });

  it('evaluates boolean truthiness and negation (!)', () => {
    expect(evaluatePropertyCondition('enable_rain.value', values)).toBe(true);
    expect(evaluatePropertyCondition('!disable_particles.value', values)).toBe(true);
    expect(evaluatePropertyCondition('!enable_rain.value', values)).toBe(false);
  });

  it('treats the mixed WE bool encodings consistently (evaluator and checkbox)', () => {
    const enc = { s0: '0', sf: 'false', s1: '1', st: 'true', n0: 0, n1: 1, bt: true, bf: false, sp: ' True ', sf2: 'FALSE', s1p: ' 1 ', s0p: ' 0 ', s100: '1.00', s01: '01', szero: '0.0', sempty: '' };
    // Bare truthiness: string '0'/'false' are OFF despite being non-empty strings.
    expect(evaluatePropertyCondition('s0.value', enc)).toBe(false);
    expect(evaluatePropertyCondition('!s0.value', enc)).toBe(true);
    expect(evaluatePropertyCondition('sf.value', enc)).toBe(false);
    expect(evaluatePropertyCondition('s1.value', enc)).toBe(true);
    expect(evaluatePropertyCondition('st.value', enc)).toBe(true);
    expect(evaluatePropertyCondition('n0.value', enc)).toBe(false);
    expect(evaluatePropertyCondition('n1.value', enc)).toBe(true);
    // Cross-encoding equality: 1 == true == '1' == 'true', and their falses match.
    expect(evaluatePropertyCondition('n1.value == true', enc)).toBe(true);
    expect(evaluatePropertyCondition('bt.value == 1', enc)).toBe(true);
    expect(evaluatePropertyCondition("n1.value == '1'", enc)).toBe(true);
    expect(evaluatePropertyCondition("s0.value == false", enc)).toBe(true);
    expect(evaluatePropertyCondition("bf.value == '0'", enc)).toBe(true);
    expect(evaluatePropertyCondition('n1.value == false', enc)).toBe(false);
    // Trimmed/case-folded string bools (' True ', 'FALSE') normalize the same
    // way in truthiness, equality, and the checkbox helper.
    expect(evaluatePropertyCondition('sp.value', enc)).toBe(true);
    expect(evaluatePropertyCondition('sf2.value', enc)).toBe(false);
    expect(evaluatePropertyCondition('s1p.value', enc)).toBe(true);
    expect(evaluatePropertyCondition('s0p.value', enc)).toBe(false);
    expect(evaluatePropertyCondition("sp.value == true", enc)).toBe(true);
    expect(evaluatePropertyCondition("sf2.value == false", enc)).toBe(true);
    expect(evaluatePropertyCondition("sp.value == 'true'", enc)).toBe(true);
    // The checkbox encoding helper agrees on every form.
    expect(propertyBoolValue('0')).toBe(false);
    expect(propertyBoolValue('false')).toBe(false);
    expect(propertyBoolValue(0)).toBe(false);
    expect(propertyBoolValue(false)).toBe(false);
    expect(propertyBoolValue('1')).toBe(true);
    expect(propertyBoolValue('true')).toBe(true);
    expect(propertyBoolValue(1)).toBe(true);
    expect(propertyBoolValue(true)).toBe(true);
    expect(propertyBoolValue(' True ')).toBe(true);
    expect(propertyBoolValue('FALSE')).toBe(false);
    expect(propertyBoolValue(' 1 ')).toBe(true);
    expect(propertyBoolValue(' 0 ')).toBe(false);
    expect(propertyBoolValue(undefined)).toBe(false);
    // Numeric spellings of 0/1: the evaluator's asBool takes the numeric path
    // ('1.00'/'01' are 1 — true; '0.0' is 0 — false; '' is Number('')===0 —
    // false). The checkbox helper must agree on every one of them; a helper
    // that only matches the exact strings 'true'/'1' diverges on '1.00'/'01'.
    expect(evaluatePropertyCondition('s100.value', enc)).toBe(true);
    expect(evaluatePropertyCondition('s01.value', enc)).toBe(true);
    expect(evaluatePropertyCondition('szero.value', enc)).toBe(false);
    expect(evaluatePropertyCondition('sempty.value', enc)).toBe(false);
    expect(evaluatePropertyCondition("s100.value == true", enc)).toBe(true);
    expect(evaluatePropertyCondition("s01.value == 1", enc)).toBe(true);
    expect(evaluatePropertyCondition("szero.value == false", enc)).toBe(true);
    expect(propertyBoolValue('1.00')).toBe(true);
    expect(propertyBoolValue('01')).toBe(true);
    expect(propertyBoolValue('0.0')).toBe(false);
    expect(propertyBoolValue('')).toBe(false);
    expect(propertyBoolValue(' 1.00 ')).toBe(true);
    expect(propertyBoolValue('00.0')).toBe(false);
  });

  it('evaluates compound && and || numeric and string comparisons', () => {
    expect(
      evaluatePropertyCondition(
        'weather_mode.value == 2 && rain_intensity.value > 0.5',
        values
      )
    ).toBe(true);
    expect(
      evaluatePropertyCondition(
        'weather_mode.value == 1 || preset_name.value == "cyberpunk"',
        values
      )
    ).toBe(true);
    expect(
      evaluatePropertyCondition(
        'weather_mode.value != 2 && rain_intensity.value <= 0.5',
        values
      )
    ).toBe(false);
  });

  it('split-result indexing follows JS semantics, with false twins pinned (swapped indices are FALSE)', () => {
    const vals = { preset_name: 'cyberpunk', tags: 'a,b,c', single: 'one' };
    // True legs: [0] is the first part, [1] the second, .length counts parts.
    expect(evaluatePropertyCondition("preset_name.value.split('b')[0] == 'cy'", vals)).toBe(true);
    expect(evaluatePropertyCondition("preset_name.value.split('b')[1] == 'erpunk'", vals)).toBe(true);
    expect(evaluatePropertyCondition("tags.value.split(',')[2] == 'c'", vals)).toBe(true);
    expect(evaluatePropertyCondition("tags.value.split(',').length == 3", vals)).toBe(true);
    expect(evaluatePropertyCondition("single.value.split(',').length == 1", vals)).toBe(true);
    // FALSE twins: the swapped indices must NOT match (an index-ignoring
    // or always-first-part implementation would wrongly pass these).
    expect(evaluatePropertyCondition("preset_name.value.split('b')[0] == 'erpunk'", vals)).toBe(false);
    expect(evaluatePropertyCondition("preset_name.value.split('b')[1] == 'cy'", vals)).toBe(false);
    expect(evaluatePropertyCondition("tags.value.split(',')[0] == 'c'", vals)).toBe(false);
    expect(evaluatePropertyCondition("tags.value.split(',').length == 2", vals)).toBe(false);
    // Out-of-range index is undefined: never equal to a present part.
    expect(evaluatePropertyCondition("tags.value.split(',')[9] == 'a'", vals)).toBe(false);
    expect(evaluatePropertyCondition("tags.value.split(',')[9]", vals)).toBe(false);
  });

  it('array (split-result) equality/relational use ToPrimitive: join for strings, numeric for bool/number, reference for array==array', () => {
    const vals = { pair: '1,2', one: '1', zero: '0', word: 'a,b', num: '2' };
    // array == array is REFERENCE equality: two distinct split results
    // with identical text are NOT equal (a String()-compare would equate).
    expect(evaluatePropertyCondition("pair.value.split(',') == pair.value.split(',')", vals)).toBe(false);
    expect(evaluatePropertyCondition("pair.value.split(',') != pair.value.split(',')", vals)).toBe(true);
    // array vs string: the join(',') text.
    expect(evaluatePropertyCondition("word.value.split(',') == 'a,b'", vals)).toBe(true);
    expect(evaluatePropertyCondition("word.value.split(',') == 'a'", vals)).toBe(false);
    // array vs bool/number: NUMERIC conversion of the join.
    expect(evaluatePropertyCondition("one.value.split(',') == true", vals)).toBe(true);
    expect(evaluatePropertyCondition("zero.value.split(',') == false", vals)).toBe(true);
    // Bool-encoded joins normalize through asBool on BOTH sides before the
    // numeric fallback (PropertyInspector.tsx:142-158): ['true'] == true
    // AND == 1, ['false'] == false AND == 0 — the same bool encoding the
    // scalar path and the relational operators apply, so equality cannot
    // disagree with '>=' on the same operands.
    const boolText = { tru: 'true', fals: 'false' };
    expect(evaluatePropertyCondition("tru.value.split(',') == true", boolText)).toBe(true);
    expect(evaluatePropertyCondition("tru.value.split(',') == 1", boolText)).toBe(true);
    expect(evaluatePropertyCondition("tru.value.split(',') == 'true'", boolText)).toBe(true);
    expect(evaluatePropertyCondition("fals.value.split(',') == false", boolText)).toBe(true);
    expect(evaluatePropertyCondition("fals.value.split(',') == 0", boolText)).toBe(true);
    expect(evaluatePropertyCondition("fals.value.split(',') == 'false'", boolText)).toBe(true);
    // Cross twins stay false: the bool-normalized values do not leak across.
    expect(evaluatePropertyCondition("tru.value.split(',') == false", boolText)).toBe(false);
    expect(evaluatePropertyCondition("fals.value.split(',') == true", boolText)).toBe(false);
    expect(evaluatePropertyCondition("tru.value.split(',') == 0", boolText)).toBe(false);
    expect(evaluatePropertyCondition("fals.value.split(',') == 1", boolText)).toBe(false);
    expect(evaluatePropertyCondition("pair.value.split(',') == true", vals)).toBe(false); // Number('1,2') is NaN
    expect(evaluatePropertyCondition("num.value.split(',') == 2", vals)).toBe(true);
    expect(evaluatePropertyCondition("pair.value.split(',') == 12", vals)).toBe(false); // not a digit-concat
    // Relational: array vs string is lexicographic on the join; array vs
    // number is numeric on Number(join).
    expect(evaluatePropertyCondition("word.value.split(',') > 'a'", vals)).toBe(true);
    expect(evaluatePropertyCondition("one.value.split(',') > 0", vals)).toBe(true);
    expect(evaluatePropertyCondition("pair.value.split(',') > 0", vals)).toBe(false); // NaN > 0
  });

  it('legacy-octal fractions/exponents are a deferred lexerror: LIVE path fails open, dead (short-circuited) branch does not', () => {
    // JS: `010.5`, `010e2`, `010.` are SyntaxErrors (legacy-octal int part
    // with fraction/exponent). On a LIVE path the evaluator fails OPEN
    // (true, no throw) rather than reading them as decimals 10.5/1000.
    for (const cond of ['weather_mode.value == 010.5', 'weather_mode.value == 010e2', 'weather_mode.value == 010.']) {
      expect(() => evaluatePropertyCondition(cond, values), cond).not.toThrow();
      expect(evaluatePropertyCondition(cond, values), cond).toBe(true);
    }
    // Fail-open is NOT a decimal reading: with weather_mode == 2 the
    // decimal reading (2 == 10.5) would be FALSE — the trues above are
    // the fail-open, which is what distinguishes them.
    // A lazily SKIPPED dead branch never reaches the lexerror: && with a
    // false LHS, and || with a true LHS, keep their plain JS results.
    expect(evaluatePropertyCondition('disable_particles.value && weather_mode.value == 010.5', values)).toBe(false);
    expect(evaluatePropertyCondition('enable_rain.value || weather_mode.value == 010.5', values)).toBe(true);
    // Non-octal leading-zero decimals stay VALID decimals (not lexerrors):
    // 019.5 == 19.5, 08e2 == 800 — true only for the matching values, so
    // these evaluations demonstrably ran instead of failing open.
    expect(evaluatePropertyCondition('rain_intensity.value == 019.5', { rain_intensity: 19.5 })).toBe(true);
    expect(evaluatePropertyCondition('rain_intensity.value == 019.5', { rain_intensity: 2 })).toBe(false);
    expect(evaluatePropertyCondition('rain_intensity.value == 08e2', { rain_intensity: 800 })).toBe(true);
    // Plain legacy octal (no fraction/exponent) is a NUMBER: 010 === 8.
    expect(evaluatePropertyCondition('weather_mode.value == 010', { weather_mode: 8 })).toBe(true);
    expect(evaluatePropertyCondition('weather_mode.value == 010', { weather_mode: 10 })).toBe(false);
  });

  it('numeric-named properties resolve via .value (a bare number is still a literal)', () => {
    const vals = { '42': 'hello', '7': true, '1_0': 'ten' };
    // `42.value` is the property NAMED "42", not the number 42 followed by
    // a member access: equality against its string value proves resolution.
    expect(evaluatePropertyCondition("42.value == 'hello'", vals)).toBe(true);
    expect(evaluatePropertyCondition('42.value == 42', vals)).toBe(false);
    expect(evaluatePropertyCondition('7.value', vals)).toBe(true);
    expect(evaluatePropertyCondition('7.value == true', vals)).toBe(true);
    // A MISSING numeric-named property is undefined (falsy), never the
    // literal's truthiness: `99.value` alone is false.
    expect(evaluatePropertyCondition('99.value', vals)).toBe(false);
    expect(evaluatePropertyCondition("99.value == 'hello'", vals)).toBe(false);
    // Without the .value suffix the same digits remain a number literal.
    expect(evaluatePropertyCondition('42 == 42', vals)).toBe(true);
    expect(evaluatePropertyCondition('42.value == 42', {})).toBe(false);
    // SPACED-DOT forms: whitespace after the dot must not break resolution
    // (`42. value` is still prop "42".value, `1_0. value` is prop "1_0" —
    // the underscore is part of the NAME here, not a numeric separator).
    expect(evaluatePropertyCondition("42. value == 'hello'", vals)).toBe(true);
    expect(evaluatePropertyCondition("42. value == 42", vals)).toBe(false);
    expect(evaluatePropertyCondition("1_0. value == 'ten'", vals)).toBe(true);
    expect(evaluatePropertyCondition('1_0. value == 10', vals)).toBe(false);
    // `42. length` does NOT resolve the property the way `.value` does:
    // verified behavior is the number literal 42. with a `.length` member
    // (String(42).length === 2) — spaced and unspaced agree (both 2, never
    // the string 'hello'.length === 5). Only `.value` is special-cased to
    // numeric-name resolution.
    expect(evaluatePropertyCondition('42. length == 2', vals)).toBe(true);
    expect(evaluatePropertyCondition('42. length == 5', vals)).toBe(false);
    expect(evaluatePropertyCondition('42.length == 2', vals)).toBe(true);
    expect(evaluatePropertyCondition('42.length == 5', vals)).toBe(false);
  });
});

describe('project.json Localization Lookup (resolveLocalizedText)', () => {
  const sampleProject: ProjectJsonSchema = {
    title: 'Neon Rain',
    type: 'scene',
    file: 'scene.json',
    general: {
      localization: {
        'en-us': {
          ui_browse_properties_scheme_color: 'Scheme Color',
        },
      },
    },
  };

  it('resolves localized keys and strips raw HTML tags on fallback', () => {
    expect(
      resolveLocalizedText('ui_browse_properties_scheme_color', sampleProject)
    ).toBe('Scheme Color');
    expect(resolveLocalizedText('<b>Rain Speed</b>', sampleProject)).toBe(
      'Rain Speed'
    );
  });

  it('does not resolve prototype keys (constructor/toString) through Object.prototype', () => {
    expect(resolveLocalizedText('constructor', sampleProject)).toBe('constructor');
    expect(resolveLocalizedText('toString', sampleProject)).toBe('toString');
    expect(resolveLocalizedText('hasOwnProperty', sampleProject)).toBe('hasOwnProperty');
    expect(resolveLocalizedText('__proto__', sampleProject)).toBe('__proto__');
  });
});

describe('markdown plain-text + oversized-label bounds (round-23 #97)', () => {
  const sampleProject: ProjectJsonSchema = {
    title: 'Neon Rain', type: 'scene', file: 'scene.json',
    general: { localization: { 'en-us': {} } },
  };

  it('oversized "<" flood: resolveLocalizedText completes <1s; output bounded at 4096 chars', () => {
    // The naive /<[^>]+>/g rescans the suffix at every '<' (~4s+
    // measured at 100k). Output is bounded (4096) and the strip is
    // single-pass, so the flood resolves fast as the truncated literal.
    const raw = '<'.repeat(100000);
    const t0 = performance.now();
    const out = resolveLocalizedText(raw, sampleProject);
    expect(performance.now() - t0).toBeLessThan(1000);
    expect(out).toBe('<'.repeat(4096));
    // Normal tag stripping still works after the flood leg.
    expect(resolveLocalizedText('<b>Rain</b>', sampleProject)).toBe('Rain');
  });

  it('round-46 #95: surrogate-CUT leg — an astral character straddling the 4096 bound is dropped whole (never a lone high surrogate); a pair fully inside survives intact', () => {
    const EMOJI = '\u{1F600}'; // 😀: 1 code point, 2 UTF-16 units (D83D DE00)
    expect(EMOJI.length).toBe(2);
    // Straddle: units 4095..4096 (0-based 4095 = high surrogate) — a
    // naive slice(0, 4096) ends on the lone HIGH surrogate.
    const straddled = resolveLocalizedText('a'.repeat(4095) + EMOJI + 'b'.repeat(100), sampleProject);
    expect(straddled).toBe('a'.repeat(4095));
    expect(straddled.length).toBe(4095);
    expect(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])/.test(straddled)).toBe(false);
    expect(/(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/.test(straddled)).toBe(false);
    // Fully inside: both units fit within 4096 — the pair survives whole.
    const inside = resolveLocalizedText('a'.repeat(4094) + EMOJI + 'b'.repeat(100), sampleProject);
    expect(inside).toBe('a'.repeat(4094) + EMOJI);
    expect(inside.length).toBe(4096);
    expect(inside.endsWith(EMOJI)).toBe(true);
  });

  it('round-46 #95: localized-label CACHE-EVICTION leg — after >512 distinct labels the oldest entry is evicted and re-resolves correctly; a changed translation never serves the stale cached text', () => {
    const bare = { title: 'Neon Rain', type: 'scene', file: 'scene.json', general: { localization: { 'en-us': {} } } } as unknown as ProjectJsonSchema;
    // Fill past the 512-entry cap (oldest-first eviction).
    for (let i = 0; i < 600; i += 1) {
      expect(resolveLocalizedText(`cache-label-${i}`, bare)).toBe(`cache-label-${i}`);
    }
    // The first label was evicted long ago: it re-resolves fresh and
    // still correctly (eviction must not corrupt or strand it).
    expect(resolveLocalizedText('cache-label-0', bare)).toBe('cache-label-0');
    expect(resolveLocalizedText('cache-label-599', bare)).toBe('cache-label-599');
    // A translation CHANGE keys differently: the new text wins even
    // though the bare label is cached under its own key.
    const renamed = {
      title: 'Neon Rain', type: 'scene', file: 'scene.json',
      general: { localization: { 'en-us': { 'cache-label-0': 'Renamed Zero' } } },
    } as unknown as ProjectJsonSchema;
    expect(resolveLocalizedText('cache-label-0', renamed)).toBe('Renamed Zero');
    // …and the bare project still resolves its own (uncached/stale-free) text.
    expect(resolveLocalizedText('cache-label-0', bare)).toBe('cache-label-0');
  });

  it('oversized "[" flood: markdownPlainText completes <1s; unmatched brackets stay literal', () => {
    // Rescanning to end-of-text per '[' is quadratic (measured ~10s
    // at 100k). The linear scan ends the link search at the first
    // unmatched '[' and emits the rest literally.
    const raw = '['.repeat(100000);
    const t0 = performance.now();
    const out = markdownPlainText(raw);
    expect(performance.now() - t0).toBeLessThan(1000);
    expect(out).toBe(raw);
  });

  it('escaped single star inside emphasis: *em \\* literal* → "em * literal" (unit)', () => {
    expect(markdownPlainText('*em \\* literal*')).toBe('em * literal');
    expect(markdownPlainText('\\*not emphasis\\*')).toBe('*not emphasis*');
  });

  it('plain-text literal */~ are PRESERVED (only paired emphasis markers strip)', () => {
    // DESIRED (views production fix): markdownPlainText currently
    // deletes EVERY */~ run, mangling plain labels ('2*3'→'23',
    // 'a * b'→'a b', '~5'→'5') that reach aria-labels/combo options.
    // Unpaired markers are literal text; paired emphasis still strips.
    expect(markdownPlainText('2*3')).toBe('2*3');
    expect(markdownPlainText('a * b')).toBe('a * b');
    expect(markdownPlainText('~5')).toBe('~5');
    expect(markdownPlainText('*em*')).toBe('em');
    expect(markdownPlainText('**bold**')).toBe('bold');
    expect(markdownPlainText('~~gone~~')).toBe('gone');
    expect(markdownPlainText('a *b* c')).toBe('a b c');
  });

  it('oversized "[a](" flood (80k): markdownPlainText completes bounded (<1s, like the "[" flood) and stays literal', () => {
    // Round-24 #97: the '[a](' pattern is the link-end scan's worst case —
    // every '[' finds its ']' quickly, then scans for the balanced ')'
    // to end-of-text (none exists). A per-'[' rescan is quadratic
    // (~1.9s measured at 80k); the bounded scan must complete like the
    // plain-bracket flood above and return the text literally.
    const raw = '[a]('.repeat(20000);
    expect(raw.length).toBe(80000);
    const t0 = performance.now();
    const out = markdownPlainText(raw);
    expect(performance.now() - t0).toBeLessThan(1000);
    expect(out).toBe(raw);
  });
});

describe('Import URL and slug parser', () => {
  it('detects Steam Workshop HTTP URLs, steam:// protocol links, and numeric IDs', () => {
    expect(
      parseImportLink('https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371&searchtext=')
    ).toEqual({ kind: 'steam_workshop', workshopId: '2841928371' });
    expect(
      parseImportLink('steam://url/CommunityFilePage/2841928371')
    ).toEqual({ kind: 'steam_workshop', workshopId: '2841928371' });
    expect(parseImportLink('2841928371')).toEqual({
      kind: 'steam_workshop',
      workshopId: '2841928371',
    });
  });

  it('detects Ian Truong Photography Album URLs and slugs', () => {
    expect(
      parseImportLink('https://iantruongphotography.com/album/bald-mountain-11-1')
    ).toEqual({ kind: 'photo_album', albumSlug: 'bald-mountain-11-1' });
    expect(parseImportLink('cape-horn-11-7')).toEqual({
      kind: 'photo_album',
      albumSlug: 'cape-horn-11-7',
    });
    // An uppercase slug is normalized to its lowercase canonical form.
    expect(parseImportLink('https://iantruongphotography.com/album/Cape-Horn-11-7')).toEqual({
      kind: 'photo_album',
      albumSlug: 'cape-horn-11-7',
    });
  });

  it('rejects lookalike hosts, wrong paths, short/trailing ids and extra segments', () => {
    // Expectations follow the backend `parse_album_slug` algorithm literally
    // (truongpaper-core models.rs): last `/album/` segment (else last `/`
    // segment), `?#` cut, ASCII-alnum/`-` charset. The backend accepts
    // lookalike-host album URLs and bare segments as album slugs — the
    // frontend must match, since both feed the same album-add path.
    const negatives = [
      // Steam lookalike host: workshop parse rejects the host, and the album
      // fallback segment is `?id=…` which cuts to empty.
      'https://steamcommunity.com.evil.example/sharedfiles/filedetails/?id=2841928371',
      // Extra path segment after the album slug stays in the slug segment and
      // fails the charset (`/` is not allowed).
      'https://iantruongphotography.com/album/bald-mountain-11-1/extra',
      // Short, trailing-junk and overlong Steam ids in `?id=` form: workshop
      // rejects, album fallback segment cuts to empty at `?`.
      'https://steamcommunity.com/sharedfiles/filedetails/?id=12345',
      'https://steamcommunity.com/sharedfiles/filedetails/?id=28419283712x',
      'https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371234',
      // Duplicate id params: only the FIRST counts, so a malformed first
      // value is not rescued by a valid second one.
      'https://steamcommunity.com/sharedfiles/filedetails/?id=abc&id=2841928371',
      'https://steamcommunity.com/sharedfiles/filedetails/?id=12345&id=2841928371',
      // Round-41 #56: TERMINAL CommunityFilePage guard (twin of the
      // filedetails arm): an id-less CommunityFilePage segment under a
      // workshop marker must NOT fall through to the album parser
      // (which would accept the bare `communityfilepage` segment as a
      // bogus album slug).
      'https://steamcommunity.com/sharedfiles/CommunityFilePage',
      'steam://url/CommunityFilePage',
      'steam://url/CommunityFilePage/',
    ];
    for (const input of negatives) {
      expect(parseImportLink(input), input).toBeNull();
    }
    // Backend-accepted album forms (lookalike hosts, /albums/ path, bare
    // host-root slug, trailing-junk bare ids, extra-segment Steam URLs).
    const albumPositives: Array<[string, string]> = [
      ['https://iantruongphotography.com.evil.example/album/bald-mountain-11-1', 'bald-mountain-11-1'],
      ['https://notiantruongphotography.com/album/bald-mountain-11-1', 'bald-mountain-11-1'],
      ['https://iantruongphotography.com/albums/bald-mountain-11-1', 'bald-mountain-11-1'],
      ['https://iantruongphotography.com/bald-mountain-11-1', 'bald-mountain-11-1'],
      ['28419283712x', '28419283712x'],
      ['12345', '12345'],
      ['steam://url/CommunityFilePage/2841928371/extra', 'extra'],
    ];
    for (const [input, slug] of albumPositives) {
      expect(parseImportLink(input), input).toEqual({ kind: 'photo_album', albumSlug: slug });
    }
  });

  it('round-46 #96: http(s) /workshop/filedetails legs — the /workshop/filedetails path prefix parses like /sharedfiles/filedetails; lookalike hosts and bad ids on that path stay rejected', () => {
    // The alternate Steam path prefix (/workshop/filedetails), over
    // BOTH schemes: http must parse exactly like https.
    for (const scheme of ['http', 'https']) {
      expect(
        parseImportLink(`${scheme}://steamcommunity.com/workshop/filedetails/?id=2841928371`),
        scheme,
      ).toEqual({ kind: 'steam_workshop', workshopId: '2841928371' });
    }
    // Zero-padded id canonicalizes on this path too.
    expect(parseImportLink('http://steamcommunity.com/workshop/filedetails/?id=0002841928371')).toEqual({
      kind: 'steam_workshop', workshopId: '2841928371',
    });
    // Lookalike host on the /workshop/ path: rejected (exact-host rule).
    expect(parseImportLink('http://steamcommunity.com.evil.example/workshop/filedetails/?id=2841928371')).toBeNull();
    expect(parseImportLink('http://notsteamcommunity.com/workshop/filedetails/?id=2841928371')).toBeNull();
    // Bad/short id on this path: no album-slug fallthrough either.
    expect(parseImportLink('http://steamcommunity.com/workshop/filedetails/?id=12345')).toBeNull();
    expect(parseImportLink('http://steamcommunity.com/workshop/filedetails/?id=abc')).toBeNull();
    // Missing id entirely: the terminal filedetails segment must not
    // fall through to the album parser as a bogus slug.
    expect(parseImportLink('http://steamcommunity.com/workshop/filedetails/')).toBeNull();
    expect(parseImportLink('http://steamcommunity.com/workshop/filedetails')).toBeNull();
  });

  it('accepts a valid steam://openurl wrapper around a Workshop link', () => {
    expect(
      parseImportLink('steam://openurl/https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371')
    ).toEqual({ kind: 'steam_workshop', workshopId: '2841928371' });
  });

  it('canonicalizes zero-padded Steam ids like the backend parser', () => {
    expect(parseImportLink('0002841928371')).toEqual({ kind: 'steam_workshop', workshopId: '2841928371' });
    expect(parseImportLink('https://steamcommunity.com/sharedfiles/filedetails/?id=0002841928371')).toEqual({
      kind: 'steam_workshop',
      workshopId: '2841928371',
    });
    // All-zero ids are not valid Workshop ids (value 0), so the backend
    // album fallback accepts them as bare slugs.
    expect(parseImportLink('000000')).toEqual({ kind: 'photo_album', albumSlug: '000000' });
    expect(parseImportLink('0000000000')).toEqual({ kind: 'photo_album', albumSlug: '0000000000' });
  });

  it('round-50 #95: normalizeGuardPath spellings — backslash separators, %2e dot-segments (all four .. spellings), plain dot segments, and tab/newline-split markers all hit the failed-workshop terminal guard (null, never a bogus album slug), while markerless album forms still parse', () => {
    const guardedNulls = [
      // Backslash separators (URL parser treats \ as / for special schemes).
      'https://steamcommunity.com/sharedfiles\\filedetails/?id=12345',
      'https://steamcommunity.com\\sharedfiles\\filedetails',
      'steam:\\url\\communityfilepage',
      'https://steamcommunity.com/sharedfiles\\CommunityFilePage',
      // %2e dot spellings.
      'https://steamcommunity.com/sharedfiles/%2e/filedetails/?id=abc',
      'https://steamcommunity.com/sharedfiles/%2E/filedetails/?id=abc',
      'https://steamcommunity.com/sharedfiles/%2e%2e/sharedfiles/filedetails/?id=12345',
      'https://steamcommunity.com/sharedfiles/.%2e/sharedfiles/filedetails/?id=abc',
      'https://steamcommunity.com/sharedfiles/%2e./sharedfiles/filedetails/?id=abc',
      'https://steamcommunity.com/%2e%2e/sharedfiles/filedetails/?id=abc',
      // Plain dot segments.
      'https://steamcommunity.com/sharedfiles/./filedetails/?id=abc',
      'https://steamcommunity.com/sharedfiles/../sharedfiles/filedetails/?id=abc',
      // Tab/LF/CR-split markers (URL parser removes them everywhere).
      'https://steamcommunity.com/sharedfiles/file\tdetails/?id=abc',
      'https://steamcommunity.com/sharedfiles/file\ndetails/?id=abc',
      'https://steamcommunity.com/sharedfiles/communi\ttyfilepage',
    ];
    for (const input of guardedNulls) {
      expect(parseImportLink(input), JSON.stringify(input)).toBeNull();
    }
    // Markerless forms are NOT guarded: host-root /album/filedetails is a
    // real album slug, and a leading-.. album path still resolves.
    expect(parseImportLink('https://iantruongphotography.com/album/filedetails')).toEqual({
      kind: 'photo_album', albumSlug: 'filedetails',
    });
    expect(parseImportLink('../album/cape-horn-11-7')).toEqual({
      kind: 'photo_album', albumSlug: 'cape-horn-11-7',
    });
  });
});

// Round-52 #95: importLinks percent-DECODED guard legs — a failed-workshop
// URL whose marker segments are percent-encoded still hits the terminal
// guard (decoded + Rust-trimmed + lowercased) and returns null instead of
// falling through to a bogus 'filedetails' album slug; malformed percent
// sequences degrade byte-wise (only exact ASCII marker matches guard).
describe('round-52 #95 parseImportLink percent-decoded guard', () => {
  const guardedNulls = [
    'https://steamcommunity.com/%73haredfiles/filedetails/?id=abc',
    'https://steamcommunity.com/sharedfiles/file%64etails/?id=abc',
    'https://steamcommunity.com/sharedfiles/%20filedetails%20?id=abc',
    'https://steamcommunity.com/%77orkshop/filedetails/?id=abc',
    'https://steamcommunity.com/sharedfiles/%66iledetails?id=abc',
    'https://steamcommunity.com/sharedfiles/filedetails%C2%85?id=abc',
    'https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371%26x',
  ];
  for (const input of guardedNulls) {
    it(`percent-encoded marker guard-nulls: ${input}`, () => {
      expect(parseImportLink(input)).toBeNull();
    });
  }
  it('malformed percent in the sharedfiles segment misses the marker byte-wise and falls through to the album slug (fallback limit pin)', () => {
    expect(parseImportLink('https://steamcommunity.com/%73haredfiles%zz/filedetails/?id=abc')).toEqual({
      kind: 'photo_album', albumSlug: 'filedetails',
    });
    // Malformed percent in the TERMINAL segment: byte-wise decode leaves
    // '%zz' in place, so the marker misses — and the raw tail is not a
    // valid slug either, so the whole input is null.
    expect(parseImportLink('https://steamcommunity.com/sharedfiles/file%64etails%zz?id=abc')).toBeNull();
  });
});

// Round-54 #96: importLinks EMPTY-segment + FEFF/C0 guard legs — an empty
// segment between `workshop` and `filedetails` must not break marker
// adjacency; FEFF-padded (raw or %EF%BB%BF) and C0-padded (%00/%01
// percent-decoded) marker segments still hit the terminal guard and
// return null instead of falling through to a bogus album slug; a
// whitespace-only terminal segment never shields the marker; controls
// INSIDE the marker word (not edge padding) still miss and fall through.
describe('round-54 #96 parseImportLink empty/FEFF/C0 guard', () => {
  const guardedNulls = [
    // Empty segment between workshop and filedetails (adjacency over NON-EMPTY segments).
    'https://steamcommunity.com/workshop//filedetails/?id=abc',
    'https://steamcommunity.com/workshop///filedetails/?id=abc',
    // FEFF-padded markers (raw char and percent-encoded spelling).
    'https://steamcommunity.com/sharedfiles/\ufefffiledetails\ufeff?id=abc',
    'https://steamcommunity.com/\ufeffsharedfiles/filedetails/?id=abc',
    'https://steamcommunity.com/sharedfiles/%EF%BB%BFfiledetails%EF%BB%BF?id=abc',
    // C0-padded markers via percent-decoding (%00 NUL, %01 SOH, %1F US edges).
    'https://steamcommunity.com/sharedfiles/%00filedetails?id=abc',
    'https://steamcommunity.com/sharedfiles/%01filedetails%1f?id=abc',
    'https://steamcommunity.com/sharedfiles/filedetails%00?id=abc',
    // Whitespace-only trailing segment must not shield the terminal marker.
    'https://steamcommunity.com/sharedfiles/filedetails/ ?id=abc',
    'https://steamcommunity.com/sharedfiles/filedetails/\u0085?id=abc',
    'https://steamcommunity.com/sharedfiles/filedetails//?id=abc',
  ];
  for (const input of guardedNulls) {
    it(`empty/FEFF/C0 guard-nulls: ${JSON.stringify(input)}`, () => {
      expect(parseImportLink(input)).toBeNull();
    });
  }
  it('control INSIDE the marker word (not edge padding) still misses the guard and falls through like the backend', () => {
    // `%00` between `file` and `details` is not edge padding: the decoded
    // segment is `file\0details`, not the marker — falls through, and the
    // raw tail is not a valid slug either, so null overall (never a bogus
    // workshop parse).
    expect(parseImportLink('https://steamcommunity.com/sharedfiles/file%00details?id=abc')).toBeNull();
  });
  it('controls: empty input and whitespace/FEFF-only input parse to null (never an album/workshop)', () => {
    for (const input of ['', '   ', '\ufeff', '\t\n', '\u0085']) {
      expect(parseImportLink(input), JSON.stringify(input)).toBeNull();
    }
  });
});

// Round-54 #95: condition length CAP boundary — a condition at exactly
// MAX_CONDITION_LENGTH (10000) still EVALUATES (true and false by
// content); one char over (10001) fails OPEN (visible) without
// evaluating, however false its content would be.
describe('round-54 #95 evaluatePropertyCondition length cap boundary', () => {
  const values = { a: true };
  const padSpaces = (base: string, total: number) => base + ' '.repeat(total - base.length);
  // Length achieved via a long IDENTIFIER (not whitespace padding, which
  // would burn the parser's step budget): name + suffix == total length.
  const byName = (total: number, suffix: string) => {
    const name = 'a'.repeat(total - suffix.length);
    return { condition: `${name}${suffix}`, values: { [name]: true } };
  };
  it('exactly at the cap evaluates by content (false stays false, true stays true)', () => {
    const falseAtCap = byName(10000, '.value == false');
    const trueAtCap = byName(10000, '.value == true');
    expect(falseAtCap.condition.length).toBe(10000);
    expect(evaluatePropertyCondition(falseAtCap.condition, falseAtCap.values)).toBe(false);
    expect(evaluatePropertyCondition(trueAtCap.condition, trueAtCap.values)).toBe(true);
  });
  it('one below the cap evaluates by content', () => {
    const below = byName(9999, '.value == false');
    expect(below.condition.length).toBe(9999);
    expect(evaluatePropertyCondition(below.condition, below.values)).toBe(false);
  });
  it('one over the cap fails OPEN (true) without evaluating — even a false condition and a negated true', () => {
    const falseOver = padSpaces('a.value == false', 10001);
    const negOver = padSpaces('!a.value', 10001);
    expect(falseOver.length).toBe(10001);
    expect(evaluatePropertyCondition(falseOver, values)).toBe(true);
    expect(evaluatePropertyCondition(negOver, values)).toBe(true);
  });

  it('round-55 #95: over-cap INVALID syntax also fails OPEN (the length gate runs before any parse — a malformed over-cap condition never evaluates to false)', () => {
    const invalidOver = padSpaces('a.value ==== ', 10001);
    const brokenOver = padSpaces('(((a.value', 10001);
    expect(invalidOver.length).toBe(10001);
    expect(evaluatePropertyCondition(invalidOver, values)).toBe(true);
    expect(evaluatePropertyCondition(brokenOver, values)).toBe(true);
  });

  it('round-55 #95: cap boundary counts UTF-16 code units — a string-literal condition at exactly 10000 units (surrogate-pair content) still EVALUATES by content; one unit over fails open even when the content would be false', () => {
    const emoji = '😀'; // 2 UTF-16 code units
    const atCapFiller = `${emoji.repeat(4993)}x`; // prefix "a.value == '" (12) + 2*4993 + 1 + "'" (1) = 10000 units
    const atCap = `a.value == '${atCapFiller}'`;
    expect(atCap.length).toBe(10000);
    expect(evaluatePropertyCondition(atCap, { a: atCapFiller })).toBe(true);
    expect(evaluatePropertyCondition(atCap, { a: 'different' })).toBe(false);
    const overByOne = `a.value == '${atCapFiller}x'`;
    expect(overByOne.length).toBe(10001);
    expect(evaluatePropertyCondition(overByOne, { a: 'different' })).toBe(true); // fail-open, never evaluated
  });
});
