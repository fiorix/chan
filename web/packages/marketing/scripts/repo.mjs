// The GitHub repository chan is developed and released from. Links on the
// site name it; the scripts that read release data from the GitHub API take
// the repository of the Actions run instead, when there is one, so they read
// the releases of the repository that is running them.

export const githubRepo = "hexcroft/chan";
export const githubRepoUrl = `https://github.com/${githubRepo}`;

export function releaseRepo(env = process.env) {
  return env.GITHUB_REPOSITORY || githubRepo;
}
