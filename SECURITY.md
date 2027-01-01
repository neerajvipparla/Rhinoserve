# Security

Rhino Serve runs as root on servers on the public internet, so please report problems privately.

## Reporting

Use **Security > Report a vulnerability** on
[the GitHub page](https://github.com/neerajvipparla/rhinoserve/security/advisories/new). Only the
maintainers can see it. Say which version you used (`rhinoserve --version`), what an attacker needs
to start with, and what they get; steps to repeat it help most. Please do not open a public issue.

You will get an answer, and credit in the advisory unless you would rather not. Fixes go into the newest
version only.

## What counts

- Getting into the dashboard, the API or a deploy without the right account or token.
- An app, or a build of a repo, that gets further than the next section says.
- A visitor's request that reaches another app, another project's data, or the server itself.
- Secrets in logs, error messages, process lists, or files that others can read.
- Installing or updating to something that was not released here.

Not counted: what somebody with root on the server, or an administrator of the dashboard, can do.
An administrator can run any code in a project, by design. Nor an app that is vulnerable by itself.

## What an app on the server can and cannot do

Every project has its own user without privileges, and its builds and its app run as that user.
The running app is also locked down by systemd; **a build has fewer limits than that**. So treat
building a repo like running a program from it, and only add repos you trust.

A running app **cannot**
- read Rhino Serve's database, or another project's files or variables;
- write outside its own release and home folders;
- gain privileges, load kernel modules, mount, or debug other processes;
- reach the cloud provider's metadata address (169.254.169.254), which hands out credentials.

A running app **can**
- use the network: call any address, including other apps and services on this server that listen on
  `127.0.0.1`. Databases and admin ports need passwords of their own, also locally;
- listen on any port above 1023. Keep a firewall that opens only the ports you need;
- read files on the server that every user may read;
- use the processor and disk, and slow others down.

This separates your own projects from each other. It shares one kernel, so it is not meant for running
strangers' code. Do not give people you do not trust a project, or turn on previews for branches they can
push to. In development mode (`--dev`) there is no separation at all.

## Checking a download

`install.sh` and `rhinoserve update` download over HTTPS only and compare the file with the SHA-256
published next to it. That catches a damaged download. It does not help if the release itself was replaced,
because the checksum would be replaced with it. For that, GitHub signs a statement of which commit
and workflow built each file. Check it with the [GitHub command line](https://cli.github.com):

```sh
gh attestation verify rhinoserve-x86_64-unknown-linux-musl.tar.gz --repo neerajvipparla/rhinoserve
```
