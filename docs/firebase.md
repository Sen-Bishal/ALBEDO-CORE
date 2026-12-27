# ALB'DO with Firebase

Firebase keeps the data, the accounts and the files. Your app is server-rendered
pages that talk to Firestore as the signed-in visitor, so your security rules
decide who sees what. This guide covers signing in with an email and a password.

## 1. Set up

```sh
npm install firebase
```

`.env` (read by `albedo dev` and `albedo test`; a production server takes it from
its environment):

```sh
FIREBASE_API_KEY=AIza...
```

`albedo.config.ts`:

```ts
env: ["FIREBASE_API_KEY"],
auth: {
  login: "/login",
  providers: { firebase: { project: "<project-id>" } },
},
```

The server fetches Google's public signing keys and checks every token itself.

## 2. The clients

Import Firestore from `firebase/firestore/lite`. The full `firebase/firestore`
holds a connection open, which server code cannot do.

`src/lib/firebase.ts`:

```ts
import { initializeApp, initializeServerApp } from "firebase/app";
import { inMemoryPersistence, initializeAuth, type User } from "firebase/auth";
import { getFirestore } from "firebase/firestore/lite";

const config = { projectId: "<project-id>", apiKey: process.env.FIREBASE_API_KEY! };

// Firestore as whoever is asking: its rules see them as `request.auth`.
export async function store() {
  const app = initializeServerApp(config, { authIdToken: accessToken() ?? undefined });
  await initializeAuth(app, { persistence: inMemoryPersistence }).authStateReady();
  return getFirestore(app);
}

// Signs people in, and forgets them when the request ends.
export const login = () =>
  initializeAuth(initializeApp(config), { persistence: inMemoryPersistence });

const MONTH = 60 * 60 * 24 * 30;

export async function remember(user: User) {
  cookies.set("firebase-token", await user.getIdToken(), { maxAge: 3600 });
  cookies.set("firebase-refresh", user.refreshToken, { maxAge: MONTH });
}

export function forget() {
  cookies.delete("firebase-token");
  cookies.delete("firebase-refresh");
}

// Firebase's own address for a new token.
export async function renew(refresh: string) {
  const answer = await fetch(
    `https://securetoken.googleapis.com/v1/token?key=${config.apiKey}`,
    {
      method: "POST",
      body: new URLSearchParams({ grant_type: "refresh_token", refresh_token: refresh }),
    },
  );
  if (!answer.ok) return forget();
  const fresh = await answer.json();
  cookies.set("firebase-token", fresh.id_token, { maxAge: Number(fresh.expires_in) });
  cookies.set("firebase-refresh", fresh.refresh_token, { maxAge: MONTH });
}
```

Both cookies are `HttpOnly` and `Secure`: no script in the browser can read them.

`store()` costs one call to Firebase per request, which is how the SDK checks the
token. A page that shows the same thing to everyone can skip it: use
`getFirestore(initializeApp(config))`.

## 3. Sign in and out

`src/routes/login.tsx`:

```tsx
import { action, type PageProps } from "albedo";
import { signInWithEmailAndPassword } from "firebase/auth";
import { forget, login, remember } from "../lib/firebase";

export const signIn = action(async ({ form }) => {
  try {
    const { user } = await signInWithEmailAndPassword(login(), form.email, form.password);
    await remember(user);
  } catch {
    return { error: { password: "That email and password do not match." } };
  }
  return { redirect: "/notes" };
});

export const signOut = action(() => {
  forget();
  return { redirect: "/login" };
});

export default function Login({ user }: PageProps) {
  return user ? (
    <form action="action:signOut" method="POST">
      <p>Signed in as {user.email}</p>
      <button type="submit">Sign out</button>
    </form>
  ) : (
    <form action="action:signIn" method="POST">
      <input name="email" type="email" />
      <input name="password" type="password" />
      <button type="submit">Sign in</button>
    </form>
  );
}
```

## 4. Stay signed in

A Firebase token lasts an hour. `src/middleware.ts` gets the next one:

```ts
import { next, redirect, type MiddlewareRequest } from "albedo/middleware";
import { renew } from "./lib/firebase";

export default async function middleware(request: MiddlewareRequest) {
  const refresh = cookies.get("firebase-refresh");
  if (request.method !== "GET" || cookies.get("firebase-token") || !refresh) return next();
  await renew(refresh);
  return redirect(request.path + (request.query ? "?" + request.query : ""));
}
```

## 5. Read and write

```
match /notes/{note} {
  allow read, delete: if request.auth.uid == resource.data.owner;
  allow create: if request.auth.uid == request.resource.data.owner;
}
```

`src/routes/notes.tsx`:

```tsx
import { action, type PageProps } from "albedo";
import { addDoc, collection, getDocs, query, where } from "firebase/firestore/lite";
import { store } from "../lib/firebase";

export const auth = "required";

export const addNote = action(async ({ form, user }) => {
  await addDoc(collection(await store(), "notes"), { text: form.text, owner: user!.subject });
  return { ok: "Saved." };
});

export default async function Notes({ user }: PageProps) {
  const mine = query(collection(await store(), "notes"), where("owner", "==", user!.subject));
  const { docs } = await getDocs(mine);
  return (
    <>
      <ul>{docs.map((note) => <li key={note.id}>{note.data().text}</li>)}</ul>
      <form action="action:addNote" method="POST">
        <input name="text" />
        <button type="submit">Add</button>
      </form>
    </>
  );
}
```

`user.subject` is the visitor's id in Firebase, the value `request.auth.uid`
holds. `user.id` is ALB'DO's own.

## 6. Files

`uploadBytes`, `uploadString`, `getBytes` and `getDownloadURL` from
`firebase/storage` work in server code. A form that sends a file posts to an
endpoint, which reads it with `await request.formData()`; the
[Supabase guide](./supabase.md#6-files) shows one. Requests are limited to 10 MiB.

## What does not work

- **`albedo test` cannot make up a signed-in visitor.** It visits signed out unless you
  give it a token the service issued: `visit("/notes", { as: visitor({ token }) })`.
- **`onSnapshot` on the server.** It needs a connection that stays open. Use it in
  the browser, inside `useEffect`.
- **Sign-in with a popup** (Google and others) runs in the browser. Send the
  `idToken` and `refreshToken` it gives you to an endpoint of your own that calls
  `cookies.set` as `remember` does.
- **`firebase-admin`.** It is written for Node. Use the client SDK as above.

The code on this page was run against a local stand-in for Firebase, not against a live
project.
