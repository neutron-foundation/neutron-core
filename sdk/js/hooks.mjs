// Module resolution hooks installed by register.mjs.
let builtins = {}

export function initialize(data) {
	builtins = data ?? {}
}

export async function resolve(specifier, context, next) {
	if (Object.hasOwn(builtins, specifier)) return { url: builtins[specifier], shortCircuit: true }
	return next(specifier, context)
}
