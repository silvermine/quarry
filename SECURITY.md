# Security policy

Quarry is in early development. Only the newest commit on `master` gets security fixes.

## Report a vulnerability

Do not open a public issue for a vulnerability. Send an email to
<jeremy@thomersonfamily.com> with:

   * what the problem is and what an attacker can do with it,
   * the steps or the request that show the problem, and
   * the commit that you tested.

You will get an answer within seven days. Please give us time to release a fix before you
publish the details.

## What is a vulnerability

The [security model](docs/security.md) tells what Quarry enforces and what the program
that calls Quarry must do. A problem is a vulnerability when Quarry does not do what that
document says. For example:

   * a search, a facet, or a get by ID returns a document that the claims cannot see,
   * a request reads or deletes objects outside its index, or
   * a small request makes a worker use very much memory or time.

These are not vulnerabilities in Quarry: a program that sends claims from input that an
end user controls, and a person who has access to the storage buckets.
