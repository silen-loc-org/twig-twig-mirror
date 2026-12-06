# GitHub Mirror

Twig can mirror its public repositories to GitHub. After a push to a repository
is accepted, the server pushes that repository's branches and tags to a GitHub
repository of the same content. The mirror is push-only: Twig sends to GitHub,
and GitHub never reads from Twig.

The mirror is off until a server administrator saves a GitHub token.

## Setting it up

1. Sign in as the user named by `ADMIN_USER` and open **Manage → GitHub**.
2. Paste a GitHub token and choose **Save token**. Twig checks the token with
   GitHub before it saves anything. A token GitHub rejects is not saved.

The token must be allowed to create public repositories under its account and
to push to them. A classic token with the `public_repo` scope does both. Check
GitHub's documentation for the permissions a fine-grained token needs.

To manage a mirror's secrets (see below), the token also needs permission to
manage Actions secrets on the mirror repositories. For a fine-grained token that
is the **Secrets** repository permission, with read and write access. For a
classic token, GitHub's documentation asks for the `repo` scope for this, which
`public_repo` alone does not give.

Once the token is saved, every public repository is mirrored on its next push.
**Turn off mirroring** deletes the saved token. Mirrors already on GitHub are
left in place.

## What is mirrored

- Only **public** repositories. A repository is private when its `.twig.toml`
  sets `private = true`. Private repositories are never sent to GitHub.
- Every branch and tag. Pull request refs (`refs/pull/*`) are Twig's own and are
  not sent.
- A branch or tag deleted in Twig is deleted from its mirror on the next push.

## Where the mirror lives

Each mirror is a repository named `{namespace}-{repo}-mirror` under the GitHub
account that owns the saved token. For example, `acme/site` mirrors to
`octo/acme-site-mirror`. The namespace is part of the name so that two
namespaces with a repository of the same name do not share one mirror.

Twig creates the GitHub repository the first time it mirrors. It creates it as
public. A repository that already exists on GitHub is pushed to as it is, and
its visibility is not changed.

## When it runs

The mirror runs in the background after a push is accepted, so a push never
waits for GitHub. Mirrors run one at a time. A mirror that fails does not affect
the push, and it is retried only on the next push to that repository.

A repository that has not been pushed since the token was saved is not mirrored
until it is pushed. To mirror all of them at once, choose **Mirror all public
repositories now** on **Manage → GitHub**. The mirrors then run in the
background, one at a time, the same way.

## Checking the results

**Manage → GitHub** lists the last result for each repository that was
mirrored: the GitHub repository name, whether the mirror succeeded, the error if
it did not, and when it ran. Private repositories do not appear in this list.

**Manage → Mirrors** lists every public repository with its mirror's GitHub
repository name and the same last result. Open a repository there to manage its
secrets.

## Secrets on a mirror

A mirror's secrets are GitHub Actions secrets on the mirror repository, so
workflows that run on the mirror on GitHub can read them. Set them from
**Manage → Mirrors**: open a repository, enter a name and a value, and choose
**Save secret**. Saving a name that already exists replaces its value.
**Delete** removes a secret from the mirror on GitHub.

- Twig never stores a secret's value. It seals the value to the mirror's public
  key, which is how GitHub requires secrets to be sent, and sends only the
  ciphertext. The value is not shown again, not even to the administrator who
  set it, and it cannot be read back from Twig.
- A name uses letters, digits and underscores, does not start with a digit, and
  does not start with `GITHUB_`, which GitHub reserves. A value can be up to
  48 KB.
- Secrets are set with the shared token, so they belong to the GitHub account of
  that token. They can be managed only for public repositories, because only
  those are mirrored.
- The mirror repository is created on GitHub the first time its repository is
  mirrored. Until then, setting a secret reports that the mirror is not on GitHub
  yet.

## Things to know

- A mirror is a copy of Twig, so it is overwritten on each push. If a GitHub
  repository with the mirror's name already exists, Twig replaces its branches
  and tags with Twig's, and deletes any branch or tag Twig does not have. Do not
  reuse a mirror name for other work.
- A repository that becomes private after it was mirrored keeps its mirror on
  GitHub. Twig does not delete it, so delete that GitHub repository yourself if
  it should no longer be public.
- The token is stored in Twig's database as it was entered, so anyone who can
  read the database file can read the token. It is never shown again in the
  web interface and is hidden from the database viewer. Revoke the token on
  GitHub if the server is compromised.
- The token is sent only to `api.github.com` and `github.com`, over HTTPS. It
  is never placed in a command line or a remote URL, so other users on the host
  cannot read it from the process list.
- Anyone with the token can read and change the mirror's secrets on GitHub.
  Revoke the token on GitHub if it should no longer have that access.
