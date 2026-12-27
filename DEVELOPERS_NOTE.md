# Developer's note

The [README](./README.md) tells you how to use ALB'DO Core. This page tells you what
it is for, where it came from and where it is going, without assuming you write
software for a living.

## What this is

To put a modern website online today, you usually need a handful of separate things.
One tool turns your code into pages. Another program runs on the server to answer
visitors. More tools handle security certificates, live updates, images, testing and
getting it all onto a machine. Each has its own settings, its own updates and its own
way of breaking, and a good part of the work is making them agree with each other.

I want to cut away what makes building for the web convoluted, and bring the pieces
together into one thing.

ALB'DO Core is that thing for the website itself. It is one file. You write your pages
in the React style many developers already know, and that file builds them, tests them
and serves them to your visitors. Node.js, the program that usually sits in the
middle, is not running on your server.

## The idea underneath

Most pages are mostly text and pictures. They still often arrive with a large amount of
code for the visitor's phone to download and run before the page is ready.

Core reads each part of your page while it builds, and works out what that part needs:

- A paragraph that never changes is sent as plain text. No code comes with it.
- Something that changes on the server, such as a shared counter, is updated by the
  server.
- Something the visitor works with directly, such as a menu that opens, gets the code
  it needs.

You don't have to label anything. The answer comes from what you wrote, and if you
change what you wrote, the answer changes with it. If you want to know why Core decided
something, `albedo doctor` will tell you.

The same thinking runs through the rest of it. **Where Core can work something out, it
shouldn't ask you. Where it can't do something, it should say so while you are
building, not fail quietly in front of your visitors.**

## Where it started

The earliest history we have kept is from March 2026. Back then this was a compiler and
a small server, written in Rust. Its first README described sorting the parts of a page
by how they behave, instead of treating them all the same. That is still the heart of
it.

A compiler alone doesn't put a website online, so the project grew over the rest of the
year: forms, live updates, HTTPS, tests, packaging, and then a built-in database,
accounts and background jobs. The goal became the whole stack in one place.

By December it was clear that this was two things for two kinds of people. Some want
everything in one place. Others already keep their data and logins with a service they
like, and only want a simpler way to build and run the site. So we split it:

- **ALB'DO Core**, which you are looking at, is free and open source. It keeps no
  data. You bring Supabase, Firebase, Neon, or anything else with a web address to call.
- **The full ALB'DO** adds the database, accounts, uploads, email and background jobs,
  and one-to-one help. It is a separate, paid product.

That is why this repository is young while the code in it is not. It starts with a
single commit from the day of the split.

## Where it is going

Core is in pre-release. It works and it is tested, and it has rough edges. These are the
ones that matter most now, and so they are where the work is heading:

- **A stable release.** The current ones are release candidates.
- **Proof against the real services.** Supabase, Firebase and Neon have been tested
  against stand-ins on our own machines, not yet against live accounts.
- **Mac.** There is no Mac build yet. One test failed there and we want to understand
  why before we offer it.
- **Pages that can say "not found" or send you elsewhere** from their own code. Today
  other parts of an app can, but a page can't.
- **Lists that update themselves** when the server draws them, as numbers and text
  already do.
- **Published measurements** against other tools. Until we have fair ones, we won't
  claim to be faster.

There are no dates here on purpose. The order may change with what people run into, and
the [release notes](./release-notes) are the record of what was actually finished.

## If you want to help

Build something small with it and tell us where it got in your way. An honest
[bug report](https://github.com/Sen-Bishal/albedo-core/issues) from a real project is
worth more to us than praise. If you would like to change the code,
[CONTRIBUTING.md](./CONTRIBUTING.md) is the place to start, and [legend.md](./legend.md)
explains the names you will meet inside.

Bishal Sen & Paushali Banerjee 
ALBEDO TECHNOLOGIES.
