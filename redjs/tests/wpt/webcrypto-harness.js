class AssertionError extends Error {}
const cases = [];
function subsetTest(register, ...args) {
  register(...args);
}
function setup() {}
function done() {}
function promise_test(run, name) {
  const skip = globalThis.wptSkip ?? /ECDH| and RSA-OAEP$|generate wrong key step|(?:en|de)capsulate(?:Key|Bits)/;
  if (skip.test(name)) return;
  cases.push({ run, name });
}
function assert_unreached(reason) {
  throw new AssertionError(reason);
}
function assert_equals(actual, expected, message) {
  if (!Object.is(actual, expected)) throw new AssertionError(`${message}: expected ${expected}, got ${actual}`);
}
function assert_not_equals(actual, unexpected, message) {
  if (Object.is(actual, unexpected)) throw new AssertionError(message);
}
function assert_true(value, message) {
  assert_equals(value, true, message);
}
function assert_false(value, message) {
  assert_equals(value, false, message);
}
function assert_array_equals(actual, expected, message) {
  assert_equals(actual.length, expected.length, message);
  expected.forEach((value, i) => assert_equals(actual[i], value, message));
}
async function promise_rejects_dom(_, expected, promise) {
  try {
    await promise;
  } catch (error) {
    assert_true(error instanceof DOMException);
    assert_equals(error.name, expected);
    return;
  }
  assert_unreached("Expected a DOMException");
}
async function runCases() {
  const failures = [];
  for (const { run, name } of cases) {
    try {
      await run({});
    } catch (error) {
      if (failures.length < 3) failures.push(name + ": " + error + " " + error.stack);
    }
  }
  if (!cases.length || failures.length) throw new Error(failures.join("\n") || "No tests registered");
  return cases.length;
}
