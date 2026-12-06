# Code signing policy

Free code signing provided by [SignPath.io](https://about.signpath.io), certificate by [SignPath Foundation](https://signpath.org).

This policy covers the Windows builds of Dashledge: the Dashledge program and its installer, built from this repository by the [Windows and Linux packages](.github/workflows/packages.yml) workflow on GitHub Actions. Windows shows **SignPath Foundation** as their publisher.

The Mac app is signed and notarized separately, with its own Apple Developer ID. The Linux AppImage and `.deb` aren't signed.

## What gets signed

- Only files built from this repository's source by that workflow: the Dashledge program and its setup program.
- The installer also carries files Dashledge doesn't build:
  - Node.js's `node.exe`, which the bundled widgets run on. It comes signed by the Node.js project and is never re-signed here.
  - The bundled widgets' JavaScript and HTML, which are source files from this repository.
- Nothing built anywhere else is signed: not a local build, and not a pull request from someone outside the team.

## Team roles

| Role | Who | What it means |
| --- | --- | --- |
| Committers and reviewers | [dgruhin-hrizn](https://github.com/dgruhin-hrizn), the maintainer and the only account with write access | Every change reaches `main` through a pull request that runs CI. A change from anyone else needs the maintainer's review before it merges ([`CONTRIBUTING.md`](CONTRIBUTING.md)). The maintainer merges their own pull requests. |
| Approvers | [dgruhin-hrizn](https://github.com/dgruhin-hrizn) | Approves each signing request in SignPath, and only for a release built from `main`. |

Everyone in these roles uses multi-factor authentication on GitHub and on SignPath.

## Privacy

Dashledge talks to the servers you add as connections, and the widgets you place talk to their own services. For example, Weather uses [Open-Meteo](https://open-meteo.com/en/terms). Dashledge has no analytics or telemetry.

Dashledge contacts two servers on its own, for updates:

- **Dashledge updates:** at launch and once a day, it asks GitHub for the latest Dashledge release. Turn this off with **Dashledge menu → Updates & about → Install Dashledge updates automatically**. On Windows and Linux the setting reads "Check for Dashledge updates automatically".
- **Plugin Directory:** at launch and once a day, it downloads the Plugin Directory's signed catalog from GitHub Pages, to see whether the plugins you installed from it have updates.

Neither request carries your connections, credentials, pages or anything else you've set up. Like any web request, it shows GitHub your IP address, and it names Dashledge as the app asking. [GitHub's privacy statement](https://docs.github.com/en/site-policy/privacy-policies/github-general-privacy-statement) covers those requests.

## Reporting a problem

To report a signed file that shouldn't have been signed, or that doesn't follow this policy, follow [`SECURITY.md`](SECURITY.md). You can also write to SignPath at support@signpath.io.
