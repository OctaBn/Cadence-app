// Module hooks for the tests: `src/` imports its neighbours without an
// extension, as Vite allows, and the Tauri bridge is swapped for a stub.
const stub = new URL("./stubs/api.ts", import.meta.url).href;

export async function resolve(specifier, context, next) {
  const fromSrc = context.parentURL?.includes("/src/");
  if (fromSrc && specifier === "./api") return { url: stub, shortCircuit: true };
  if (fromSrc && specifier.startsWith(".") && !/\.\w+$/.test(specifier)) return next(`${specifier}.ts`, context);
  return next(specifier, context);
}
