# yawn-image

`<Image>` for files of `assets/` and for images that live elsewhere. The server resizes them and sends the format the browser accepts, and the component writes the `srcset`.

```toml
# Cargo.toml
[dependencies]
yawn-image = "0.2"
```

```rust
// src/server.rs
pub fn configure(app: yawn::server::App) -> yawn::server::App {
    app.merge(yawn_image::router())
}
```

```rust
use yawn_image::Image;

<Image src={asset("hero.jpg")} width={1200} height={600} alt="..." sizes="(min-width: 40rem) 50vw, 100vw" />
<Image src={post.cover_url.clone()} width={800} height={400} alt="..." />
<div style="position: relative; height: 12rem">
    <Image src={post.cover_url.clone()} fill={true} alt="..." placeholder="blur" />
</div>
```

| prop | |
| --- | --- |
| `src` | an `asset("...")` or a URL |
| `alt` | required |
| `width`, `height` | the size the image is shown at; set the `width` and `height` attributes |
| `sizes` | the `sizes` attribute; with it the `srcset` lists every width |
| `fill` | the image covers its parent, which needs `position: relative` |
| `priority` | `loading="eager"` and `fetchpriority="high"` |
| `placeholder` | `"blur"` shows a small blurred copy until the image has loaded |
| `quality` | one of the `quality` values of `Yawn.toml` |
| `tag` | tags (comma separated) for `yawn::http::cache::expire_tag` and `revalidate_tag` |
| `class` | the `class` attribute |

The `<img>` it renders points at `/_yawn/image?url=…&w=…`, which fetches the source through `yawn::http`, resizes it, encodes it by the `Accept` header of the request and answers with `Vary: Accept`. A JPEG, PNG or WebP with an EXIF orientation is turned accordingly. SVG, AVIF and animated images (GIF, APNG, animated WebP) are sent as they are. A blurred placeholder of an image from another server shows from the second render of the page on.

## Yawn.toml

```toml
[images]
remote = ["https://cms.example/wp-content/**"]
widths = [320, 640, 960, 1280, 1920]
formats = ["webp"]
quality = 75
min_ttl = "4h"
cache_size = "1GiB"
```

A URL that no `remote` pattern matches and a width or quality that is not listed get a 400. `*` in a pattern stands for anything but `/`, `**` for anything. Files of `assets/` need no pattern. `quality` may be a list (`[50, 75]`), the first is the default.

`formats` lists what the server may send, the first one the browser accepts wins; a browser that accepts none gets a JPEG, or a PNG for an image with transparency. `["avif", "webp"]` needs the `avif` feature of the crate:

```toml
yawn-image = { version = "0.2", features = ["avif"] }
```

The results are kept in `.yawn/images` and survive a restart. An entry is fresh for the `Cache-Control` of the source, or for `min_ttl` when that is longer. A stale entry is sent while a new one is made in the background; a file of `assets/` that changed is made again at once. When the directory is larger than `cache_size`, the least recently used images go first.

A source with a `tag` is reached by `yawn::http::cache::revalidate_tag` (the image is made again after the next request) and `expire_tag` (the image is dropped).
