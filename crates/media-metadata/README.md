# robius-media-metadata

Get the length, size, and a preview picture of a video, or the length of an audio file,
using the platform's own media APIs, without depending on any particular UI toolkit.

This is meant for apps that send or list media files, e.g., a chat app whose messages show a video's preview before anyone downloads the video.
It doesn't play media.

```rust,no_run
use robius_media_metadata::MediaFile;

let video = MediaFile::open("holiday.mp4")?;
println!("{:?} long, {:?} pixels", video.duration(), video.video_size());

// A picture that's at most 800x600.
let preview = video.preview((800, 600))?;
println!("{}x{}: {} bytes of RGBA", preview.width, preview.height, preview.rgba.len());
# Ok::<(), robius_media_metadata::Error>(())
```

* The size and the pictures are what a player shows: upright, without hidden borders, and with square pixels.
* `preview()` gets the first picture, or a later one if the video starts out black, for example. Use `frame_at()` for the picture at a certain time.
* On Android, `open_uri()` takes the `content://` URI of a file that the user picked, so your app doesn't need to copy that file first.
* Playlists don't count as media files, and this crate doesn't follow references to other files. So a file that someone sent you can't make your app open your own files, or connect to a server.

Any thread can call these functions, and a `MediaFile` can move to another thread.
Most files take a fraction of a second, but some take longer, so don't call these functions on the thread that runs your UI.

## Platforms

| Platform | Uses | Requirements |
| --- | --- | --- |
| macOS, iOS | ✅ AVFoundation (`AVURLAsset`, `AVAssetImageGenerator`) | macOS 10.12+, iOS 10+ |
| Android | ✅ `MediaMetadataRetriever`, and `MediaExtractor` for videos whose pixels aren't square (API 24+) | API 19+, or API 21+ since Rust 1.82, as Rust's Android targets require |
| Windows | ✅ Media Foundation (`IMFSourceReader`) | Windows 10+, and the Media Feature Pack on its "N" editions |
| Linux | ✅ GStreamer (`playbin`), or FFmpeg (`libavfilter`) if GStreamer isn't there or can't decode the file | GStreamer 1.10+ with its "base" and "good" plugins, or FFmpeg 4+ |

Media Foundation, GStreamer, and FFmpeg are loaded at runtime, so your app builds and starts without them.
This crate doesn't ship any of them, it only uses what's installed.

Most Linux desktops come with GStreamer, but often without its decoders for H.264 and HEVC.
Some of those, like Kubuntu, have FFmpeg's decoders instead. Plain Ubuntu has neither until the user installs its media codecs.

Which files can be read depends on the platform and its codecs.
MP4 files with H.264 video usually work everywhere, but Apple's platforms can't open WebM and MKV files, for example, and Android can't open AVI files.
Apple's platforms also go by a file's extension, so they can't open a file that has none, or the wrong one.
If the platform can't open or decode an MP4, MOV, WebM, or MKV file, this crate gets the length and size from the file's headers itself, so that only the pictures are missing.
It always does that for the length, which many platforms get wrong for fragmented MP4 files, e.g., those that browsers record.
The exception is a file that you open by its URI on Android or Windows: then the length is what the platform says, and Android doesn't know that of a fragmented file.
Android also gets only the first picture of a fragmented file that has no index, and only key frames of an MKV file.

The length of an MP3 file with a varying bitrate but no header that tells its length is only an estimate on Android, on Windows, and with FFmpeg.

The platform converts the colors of HDR videos to sRGB, so their pictures can look darker or paler than the video does on an HDR screen.

On Android, Makepad apps need no setup, and other apps have to set up [`robius-android-env`](https://github.com/project-robius/robius-android-env#usage-of-this-crate-for-other-ui-toolkits).

## How does this compare to other crates?

There are some great crates around this topic, and one of them might suit your app better than ours!
Here's how they looked to us in December 2026:

| Crate | Pick it if you want... | Good to know |
| --- | --- | --- |
| [`viso-video`](https://crates.io/crates/viso-video) 0.3 | to go through a video picture by picture, encode videos, or stream them, like for a video call. Like this crate, it uses the platform's own media APIs, on the same five platforms. | It doesn't turn a phone's portrait videos upright, and it doesn't open audio files. |
| [`nom-exif`](https://crates.io/crates/nom-exif) 3.8 | the metadata of photos, too, like when and where they were taken. It's pure Rust, so you get the same result everywhere. | It doesn't get pictures of a video, and it says that portrait videos are landscape ones. The only videos it reads are MP4, MOV, 3GP, MKV, and WebM files. |
| [`mediaprobe`](https://crates.io/crates/mediaprobe) 0.5 | to know *everything* about a video file: its codecs, HDR, languages, chapters, tags, and so on. It's also pure Rust. | It doesn't get pictures, and it needs Rust 1.97. |
| [`lofty`](https://crates.io/crates/lofty) 0.26 | to read or edit the tags and cover art of audio files. Yep, pure Rust, too. | It's only for audio files. |
| [`ffmpeg-next`](https://crates.io/crates/ffmpeg-next) 9 | to do anything you can think of with nearly any media file ever made, and get the same result everywhere. | On most platforms, you have to ship FFmpeg with your app. That makes your app a lot bigger, and the licenses and patents of the codecs become your problem. |
| [`gstreamer`](https://crates.io/crates/gstreamer) 0.25 | to play media, or build your own media pipelines. | Same story as FFmpeg, except that most Linux desktops already have it. You also need its development packages to build your app. |

So why did we make another one?
We wanted a chat app to show the length, size, and preview of a video on all five platforms, without making the app much bigger.
The OS already knows how to do all of that, so this crate just asks it nicely, and leaves the codecs to the OS, too.

The downside is that you can only read what the OS can read.
If you need every file to work on every device, ship FFmpeg with your app and use `ffmpeg-next`.

"Wait, doesn't this crate use FFmpeg, too?" Only on Linux, only if it's already installed, and only for files that GStreamer can't handle.
We don't ship it, and your app doesn't need it to build or start.
