**JOJO Server 1.3.0** - a free local web server for Windows.

## New in this version
- **SMS catcher** - like Mailpit, but for text messages. Point your SMS gateway URL at `http://127.0.0.1:8026/send` and every SMS your app sends shows up on the new **SMS** page instead of reaching a real phone. Works with GET, form and JSON requests and the usual field names, and also answers like Twilio and Vonage. One-click "Copy code" for OTPs.
- **Request timeout** setting (Settings → Web server) for slow pages and long PHP scripts.
- The Nginx upload limit now follows PHP `post_max_size`.
- Composer shows its version, and **Update** tells you when it is already the newest.
- Small layout fixes in the Sites, Mail and Workers pages.

## How to install
1. Download **JOJO-Server_1.3.0_x64-setup.exe** below and run it.
2. Windows may say "Unknown publisher" because the installer is not code-signed yet. Choose **More info**, then **Run anyway**.
3. On the Dashboard click **Install recommended stack**, then **Start All**.

Requires 64-bit Windows 10 or 11. MIT license. Report problems in [Issues](https://github.com/hridoysarker6/jojo-server/issues).
