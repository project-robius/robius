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
| Linux | ✅ GStreamer (`playbin`) | GStreamer 1.10+ with its "base" and "good" plugins, and a decoder for what's in the file, e.g., its "libav" plugin for H.264, HEVC, and AAC |

Media Foundation and GStreamer are loaded at runtime, so your app builds and starts without them.

Which files can be read depends on the platform and its codecs.
MP4 files with H.264 video usually work everywhere, but Apple's platforms can't open WebM and MKV files, for example, and Android can't open AVI files.
Apple's platforms also go by a file's extension, so they can't open a file that has none, or the wrong one.
If the platform can't open or decode an MP4, MOV, WebM, or MKV file, this crate gets the length and size from the file's headers itself, so that only the pictures are missing.
It always does that for the length, which many platforms get wrong for fragmented MP4 files, e.g., those that browsers record.
The exception is a file that you open by its URI: then the length is what the platform says, and Android doesn't know that of a fragmented file.
Android also gets only the first picture of a fragmented file that has no index, and only key frames of an MKV file.

The length of an MP3 file with a varying bitrate but no header that tells its length is only an estimate on Android and Windows.

The platform converts the colors of HDR videos to sRGB, so their pictures can look darker or paler than the video does on an HDR screen.

On Android, Makepad apps need no setup, and other apps have to set up [`robius-android-env`](https://github.com/project-robius/robius-android-env#usage-of-this-crate-for-other-ui-toolkits).
