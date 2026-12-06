# GitHub Mirror

Twig can mirror its public repositories to GitHub. After a push to a repository
is accepted, the server pushes that repository's branches and tags to a GitHub
repository of the same content. The mirror is push-only: Twig sends to GitHub,
and GitHub never reads from Twig.

The mirror is off until a server administrator saves a GitHub token.

Everything is managed on one page, **Manage → GitHub**, in four steps from top
to bottom.

## 1. GitHub account

Paste a GitHub token and choose **Save token**. Twig checks the token with
GitHub before it saves anything. A token GitHub rejects is not saved.

The token must be allowed to create public repositories and push to them. A
classic token with the `public_repo` scope does both. To manage a mirror's
secrets, the token also needs permission to manage Actions secrets on the mirror
repositories: for a fine-grained token, the **Secrets** repository permission
with read and write access; for a classic token, the `repo` scope.

To remove a mirror (see below), the token must be allowed to delete
repositories: the `delete_repo` scope for a classic token, or the
**Administration** repository permission with write access for a fine-grained
token.

**Mirror all public repositories now** queues a mirror of every public
repository whose mirror is on. **Turn off mirroring** deletes the saved token.
Mirrors already on GitHub are left in place.

## 2. Repositories

Every public repository is listed with its mirror, whether the mirror is on,
and the last result. The list shows 25 repositories at a time. Type part of a
namespace or repository name in the search box to narrow it. Choose **Manage**
on a row to open its step 3.

## 3. The mirror of the chosen repository

**Owner** chooses the GitHub account or organization the mirror is pushed to.
The token's own account is the default. The other choices are the
organizations the token can see. If the organizations cannot be listed, the
page says so and the account is still available. A token that cannot see an
organization needs the `read:org` scope (classic) or the organization
permission (fine-grained).

Changing the owner does not move an existing mirror. The next push creates the
mirror under the new owner, and the mirror at the old owner stays until it is
removed on GitHub.

The mirror is named `{namespace}-{repo}-mirror` under the chosen owner. For
example, `acme/site` mirrors to `octo/acme-site-mirror`, or to
`widgets/acme-site-mirror` when the owner is the `widgets` organization. The
namespace is part of the name so that two namespaces with a repository of the
same name do not share one mirror. Twig creates the GitHub repository the first
time it mirrors, as public. A repository that already exists on GitHub is
pushed to as it is, and its visibility is not changed.

**Remove mirror** deletes the GitHub repository that Twig last pushed to, and
turns mirroring off for the Twig repository. Nothing else is deleted, so a
repository on GitHub that Twig did not push to is left alone. Because the next
push would otherwise create the mirror again, a removed repository is not
mirrored until its mirror is turned on again with **Turn on mirroring**, which
mirrors it at once. If GitHub refuses the deletion, nothing changes. Removing
deletes the GitHub repository and its history, and this cannot be undone.

Below the mirror, **Secrets on this mirror** lists the GitHub Actions secrets of
the mirror, with the name and the date each was last set, and sets or deletes
them. Each mirror has its own secrets, which are stored on GitHub under the
chosen owner.

## 4. Owner of every mirror

**Set owner on all mirrors** chooses one owner, the same choices as in step 3,
for every public repository. Each repository's mirror is pushed to that owner
now, in the background, and the next push uses it. This is how to move all
mirrors to an organization at once.

Mirrors that are off keep the owner for when they are turned on, and they are
not mirrored until then. Mirrors already on the previous owner are not deleted,
because deleting repositories on GitHub is not reversible. Remove them in step 3
when they are no longer wanted. This overwrites the owner of every repository,
including any you set in step 3.

## 5. Secrets on every mirror

**Save on all mirrors** sets one secret on the mirror of every public repository
whose mirror is on. Each value is sealed to that mirror's own key. The result
says how many mirrors got the secret and names each mirror that did not, with
the reason. A mirror that has not been created on GitHub yet is one of those.
Mirrors that are off are skipped and counted. Mirrors that did get the secret
keep it, so run the form again once the missing mirrors exist. This form sets
secrets only; to delete one, use **Delete** on that mirror's step 3.

## What is mirrored

- Only **public** repositories. A repository is private when its `.twig.toml`
  sets `private = true`. Private repositories are never sent to GitHub, and they
  are not listed on this page.
- Every branch and tag. Pull request refs (`refs/pull/*`) are Twig's own and are
  not sent.
- A branch or tag deleted in Twig is deleted from its mirror on the next push.

## When it runs

The mirror runs in the background after a push is accepted, so a push never
waits for GitHub. Mirrors run one at a time. A mirror that fails does not affect
the push, and it is retried only on the next push to that repository.

The result of the last attempt is shown in step 2 for each repository: whether
it succeeded, the error if it did not, and when it ran. The last result records
the owner and name that were last pushed to successfully, so **Remove mirror**
deletes the right repository even after the owner was changed. A failed attempt
to a new owner does not change that record.

## Secrets

- Twig never stores a secret's value. It seals the value to the mirror's public
  key, which is how GitHub requires secrets to be sent, and sends only the
  ciphertext. The value is not shown again, not even to the administrator who
  set it, and it cannot be read back from Twig.
- A name uses letters, digits and underscores, does not start with a digit, and
  does not start with `GITHUB_`, which GitHub reserves. A value can be up to
  48 KB.
- Secrets are set with the shared token, so they belong to the GitHub account or
  organization of the mirror. They can be managed only for public repositories,
  because only those are mirrored.
- Until a mirror is created on GitHub, setting a secret reports that the mirror
  is not on GitHub yet.

## Things to know

- A mirror is a copy of Twig, so it is overwritten on each push. If a GitHub
  repository with the mirror's name already exists, Twig replaces its branches
  and tags with Twig's, and deletes any branch or tag Twig does not have. Do not
  reuse a mirror name for other work. The same applies to **Remove mirror**: it
  deletes the repository Twig last pushed to, whatever else it contains.
- A repository that becomes private after it was mirrored keeps its mirror on
  GitHub. It is not listed here any more, so delete that GitHub repository
  yourself if it should no longer be public.
- Changing the owner leaves the old mirror in place. Remove it from step 3
  before the owner change, or delete it on GitHub yourself.
- The token is stored in Twig's database as it was entered, so anyone who can
  read the database file can read the token. It is never shown again in the web
  interface and is hidden from the database viewer. Revoke the token on GitHub if
  the server is compromised.
- The token is sent only to `api.github.com` and `github.com`, over HTTPS. It is
  never placed in a command line or a remote URL, so other users on the host
  cannot read it from the process list.
- Anyone with the token can read and change the secrets of every mirror, and
  delete mirrors, on GitHub. Revoke the token on GitHub if it should no longer
  have that access.
