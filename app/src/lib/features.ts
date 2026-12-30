// The desktop package builders enable this alongside the daemon, CLI and
// gateway when a verified stem bundle is supplied.
export const STEMS_ENABLED = import.meta.env.VITE_STEMS === "1";
