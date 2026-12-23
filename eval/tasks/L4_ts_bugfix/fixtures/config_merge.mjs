/**
 * Deep-merge two configuration objects (eval fixture with 2 intentional bugs).
 *
 * @param {Record<string, unknown>} base
 * @param {Record<string, unknown>} override
 * @returns {Record<string, unknown>}
 */
export function deepMerge(base, override) {
  const result = { ...base };
  for (const [key, val] of Object.entries(override)) {
    // BUG 1: does not skip __proto__ / constructor / prototype keys
    // BUG 2: typeof [] === "object", so arrays are mistakenly merged as plain objects
    if (val && typeof val === "object" && result[key] && typeof result[key] === "object") {
      result[key] = deepMerge(result[key], val);
    } else {
      result[key] = val;
    }
  }
  return result;
}
