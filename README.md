# Vorma

We’re rewriting Vorma in [Blood](https://blood-lang.org/)! 🩸

Vorma is a full-stack framework for web, desktop, and mobile apps. You’ll be able to write your entire app in Blood.

And yes, that includes the UI in your browser.

The Blood version is coming very soon.

We already have working prototypes of Vorma’s build system. While we finish the rewrite in private, here’s a first look at the API.

If you want the same feature in your web, desktop, and mobile apps, how much of it can you write just once?

## Routing and rendering

When a function on your server already returns what your UI needs, a Vorma route can pass that value straight to the function that renders your UI in the browser.

Both functions use the same Blood type, and you don’t have to write a separate API.

```blood
pub fn routes(mut app: vorma.Router)
    needs { MusicLibrary }
{
    app.route("/albums/:id", album_view) { id: AlbumId =>
        try MusicLibrary.album(id)
    }
}

pub fn album_view(album: Album) -> vorma.View {
    vorma.column([
        vorma.heading(album.title),
        vorma.text(album.artist),
        vorma.list(album.tracks, track_row),
    ])
}
```

Even with thousands of routes, the browser never needs the full route table.

The server matches nested routes by default. Parent and child views load data concurrently.

You can opt into client-side routing for parts of your app, and the server enforces access rules either way.

## SEO for dynamic apps

If the browser renders your UI, what can a search engine read without running your app?

For each public URL, Vorma can include a title, description, Open Graph tags, and JSON-LD in the initial HTML. You can generate them from live data on every request.

Even in a highly dynamic app, a route can load data once for SEO, link previews, and the UI.

Vorma can send that data with the initial HTML, so the browser can render your UI without hydration or a separate API request.

## Across devices

On the web, a feature might get its data from a server. On your phone, the same feature might need to work offline.

Blood’s `needs` and `provide` let each app supply its own implementation of a service. You can share the whole feature, right down to the UI.

```blood
pub service MusicLibrary {
    fn album(id: AlbumId) -> Album fails { MusicError };
}

provide { LocalLibrary(index) } {
    try open_album(id)
}
```

## Distributed systems

Vorma will include durable workflows and other optional tools for building distributed systems on PostgreSQL.

If a server shuts down while a workflow waits for an event, Vorma can resume the workflow on another server when the event arrives, even days later.

## Building with agents

If you can write a feature once, you should be able to change it in one place.

Your coding agent will be able to ask Vorma which apps and background workers depend on a shared function and why. Vorma will automatically verify that they all compile with the agent’s changes.

What would you build if you didn’t have to choose a platform first?

[Give Vorma a star on GitHub](https://github.com/samueljcook/vorma) so it’s easy to find again, and [follow @VormaDev on X](https://x.com/VormaDev) to hear when you can try the Blood version.
