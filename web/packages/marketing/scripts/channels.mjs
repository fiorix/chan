// Where each package channel publishes, for the install page's commands.
// Each owner comes from the repository variable of the same name that
// .github/workflows/publish-downstream.yml publishes with; the release and
// Pages builds pass those variables in the environment, so the page names the
// channels the release went to. An unset variable keeps the channel in the
// fiorix namespace, as the workflow does.

const defaultOwner = "fiorix";

function owner(env, name, pattern) {
  const value = (env[name] ?? "").trim() || defaultOwner;
  if (!pattern.test(value)) throw new Error(`${name} is not a valid owner: ${JSON.stringify(value)}`);
  return value;
}

export function packageChannels(env = process.env) {
  const name = /^[A-Za-z0-9][A-Za-z0-9._-]*$/;
  // COPR spells a Fedora group owner @group.
  const coprName = /^@?[A-Za-z0-9][A-Za-z0-9._-]*$/;
  return {
    homebrewTap: `${owner(env, "HOMEBREW_TAP_OWNER", name)}/tap`,
    launchpadPpa: `ppa:${owner(env, "LAUNCHPAD_PPA_OWNER", name)}/chan`,
    coprProject: `${owner(env, "COPR_OWNER", coprName)}/chan`,
    dockerNamespace: owner(env, "DOCKERHUB_NAMESPACE", name),
  };
}
