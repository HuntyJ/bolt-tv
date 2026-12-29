<img src="assets/logo.svg" alt="" width="96">

# Bolt TV

A lightweight app for watching live TV from an Enigma2 satellite or cable receiver on your home network. It runs on computers, and on televisions with Android.

Bolt TV is written in Rust. Video and audio are decoded in Rust too, without FFmpeg or other C media libraries.

## Status

Bolt TV is at an early stage. It is developed and tested on Linux with a Zgemma H11S running openATV 7.6. It also works on Windows with a real receiver. The macOS version has passed automatic checks, but has not been tried with a real receiver yet. The [Android version](#android) is made for televisions and has no touch controls for phones and tablets yet. iOS may follow.

What works:

- All the receiver's bouquets and channels
- A programme guide for the week ahead, as a grid or for one channel
- MPEG-2 (standard definition), H.264 and H.265 video, including interlaced channels
- 4K (UHD) channels, with HDR pictures converted for normal screens
- H.265 decoding on the graphics card, or on the processor where that is not possible
- MPEG, AAC, Dolby Digital and Dolby Digital Plus sound
- DVB and teletext subtitles
- Search, and a list of favourites
- Preferred sound languages, plus a separate choice for each channel
- Freeing the receiver's tuner when the television is using it

What does not work yet:

- Teletext pages other than subtitles, and teletext subtitles in Greek, Cyrillic, Arabic or Hebrew letters
- HDR output to HDR screens
- Decoding H.264 and MPEG-2 on the graphics card. The processor does that.
- Channels the receiver sends still encrypted. Bolt TV does not decrypt anything.
- Encrypted connections (HTTPS) to the receiver
- IPTV channels, which the receiver gets from the internet. Bolt TV leaves them out of the channel list.

## Installing

Download the app for Windows, macOS, Linux or Android from the [releases](https://github.com/HuntyJ/bolt-tv/releases). It does not come from an app store, so Windows, macOS and Android ask you to allow it the first time. The notes of each release say how.

## Building

You need a recent stable [Rust](https://rustup.rs) (developed with 1.101). On Linux you also need `pkg-config` and the development files for ALSA and Fontconfig. On Debian or Ubuntu:

```sh
sudo apt install build-essential pkg-config libasound2-dev libfontconfig-dev
```

Then build and start the app:

```sh
cargo run --release -p bolt-app
```

Use a release build for watching: debug builds are slower.

### 4K channels

4K channels use H.265, which Bolt TV decodes on the graphics card if its driver supports Vulkan Video for H.265. This has only been tried on an NVIDIA GeForce RTX 4070 Ti under Linux. You can turn it off in Settings.

Without such a graphics card, or if it cannot handle a channel, Bolt TV decodes on the processor. For 4K that is demanding: a six-core Intel Core i7-8700K just about manages 50 pictures a second. When the computer cannot keep up, Bolt TV leaves out some pictures, so movement is less smooth but the sound stays in step.

Building for your own processor helps then. The result may not start on an older computer:

```sh
RUSTFLAGS="-C target-cpu=native" cargo run --release -p bolt-app
```

### Android

The Android version is made for televisions and streaming sticks with Android 8 or later, and has been tried on an NVIDIA Shield TV and a Fire TV Stick (3rd generation). Both use the 32-bit version. The 64-bit version is untried. On the Fire TV Stick the picture appears after about three seconds, and the menus after about eight.

Building it needs Python, an Android SDK with a platform, build tools and an NDK, and a JDK:

```sh
rustup target add armv7-linux-androideabi aarch64-linux-android
export ANDROID_HOME=~/Android/Sdk JAVA_HOME=/path/to/jdk
crates/bolt-android/android.sh bolt-tv.apk armv7-linux-androideabi aarch64-linux-android
adb install bolt-tv.apk
```

On a remote control, the middle button opens the options while you watch, Left opens the channel list, and Up and Down change the channel. Where you have to type, for example an address, letters appear on the screen to pick from. A password is kept encrypted with a key from the Android Keystore.

## Using it

The receiver needs OpenWebif, which most Enigma2 images include, and streaming, usually on port 8001.

When Bolt TV first starts, it looks for receivers on your network. Choose yours, or enter its address, for example `192.168.1.10`. If OpenWebif uses another port than 80, the search does not find the receiver; add the port to the address, as in `192.168.1.10:8080`. The next two pages ask for your languages and playback options.

If the receiver needs a login or streams on another port, tick **Password and port**. Bolt TV keeps the password in your computer's encrypted password store, such as Windows Credential Manager, the macOS keychain, GNOME Keyring or KWallet, and never in its own settings file. Without such a store, you enter the password each time Bolt TV starts.

To change the receiver later, press **S** and choose **Change**. The current channel keeps playing until the new connection works.

| Key | Action |
| --- | --- |
| Up / Down | Change channel, or move through the channel list when it is open |
| Left / Right | Change bouquet in the channel list |
| Enter | Open the channel list, or watch the selected channel |
| Esc | Show or hide the channel list |
| / or Ctrl+F | Search all channels |
| B | Add the channel to your favourites, or remove it |
| G | Programme guide for the bouquet |
| Shift+G | Programme guide for one channel |
| A | Sound tracks for this channel |
| T | Subtitles for this channel |
| W | Stretch a 4:3 picture, or show it in its original shape |
| + / - | Volume |
| F or F11 | Full screen |
| S | Settings |

### Programme guide

Press **G** for the guide. The channel you are watching keeps playing in the corner.

| Key | Action |
| --- | --- |
| Up / Down, Page Up / Page Down | Move between channels |
| Left / Right | Move between programmes |
| Ctrl+Left / Ctrl+Right | Go back or forward a day |
| Home | Go back to now |
| Tab / Shift+Tab | Next or previous bouquet |
| Enter | Watch the selected channel |
| Shift+G | Show everything known about the selected channel's programmes |
| G or Esc | Close the guide |

With a mouse, click a programme to read about it, and click it again or click the channel's name to watch. The guide is only as complete as what the receiver has collected.

### Favourites and search

Press **B** to add the channel you are watching to your favourites, or the selected one if the channel list is open. You can also click the star beside it. Favourites come before the receiver's own bouquets, and are kept on this computer, not on the receiver.

Search ignores accents, capitals and spaces, so `rtl 2` finds RTL2.

### Sound languages

Choose a first and second language in Settings. To use something else on one channel, press **A** and pick a track. Bolt TV remembers it for that channel until you choose **Automatic**.

Some broadcasters use private codes instead of a language. Sky Deutschland's `qae` and `qaf` can be chosen in Settings like any other language.

### Subtitles

Subtitles are off at first. Press **T** to see what the channel offers and pick one. Bolt TV remembers it for that channel until you choose **Automatic**.

To have subtitles on every channel, choose a language in Settings. Many channels list one set of subtitles that is empty for most programmes and another for the hard of hearing. Bolt TV then shows whichever has something to say.

### When the tuner is busy

A receiver with one tuner may be unable to stream while its television is showing another channel. By default, Bolt TV then switches the receiver to standby, which turns off the television's picture. It never does this during a recording. You can turn it off in Settings.

## Code layout

| Crate | Purpose |
| --- | --- |
| `bolt-enigma2` | Talks to the receiver: channels, guide, streams and standby |
| `bolt-media` | Reads the transport stream, decodes it, and keeps picture and sound together |
| `bolt-app` | The interface, built with [Slint](https://slint.dev), and the desktop app |
| `bolt-android` | Runs the interface on Android |

Run the tests with `cargo test --workspace`. They do not need a receiver.

## Licence

Bolt TV is licensed under the [GNU General Public License, version 3 only](LICENSE).
