// The GitHub repository chan is developed and released from. Links on the
// site name it.

export const githubRepo = "hexcroft/chan";
export const githubRepoUrl = `https://github.com/${githubRepo}`;

// The scripts that read release data from the GitHub API take the repository
// of the Actions run, so they read the releases of the repository running
// them. A local run falls back to fiorix/chan, which GitHub redirects to
// hexcroft/chan once the repository has moved.
export function releaseRepo(env = process.env) {
  return env.GITHUB_REPOSITORY || "fiorix/chan";
}
