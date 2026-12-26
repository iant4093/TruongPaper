// Run the actual portable player in macOS's native WebKit. This is intentionally
// independent of WebView2, the editor's mock IPC and the Windows installer test.
import AppKit
import WebKit

guard ProcessInfo.processInfo.environment["GITHUB_ACTIONS"] == "true" else {
    fatalError("This check is for the disposable macOS runner.")
}

final class ResultHandler: NSObject, WKScriptMessageHandler {
    func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
        print(message.body)
        exit(message.body as? String == "WebKit Creator playback passed" ? 0 : 1)
    }
}

let app = NSApplication.shared
let config = WKWebViewConfiguration()
config.userContentController.add(ResultHandler(), name: "test")
let frame = NSRect(x: 20, y: 20, width: 640, height: 360)
let window = NSWindow(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
let view = WKWebView(frame: frame, configuration: config)
window.contentView = view
window.orderFrontRegardless()
let player = try String(contentsOfFile: "src/creator/runtime.js", encoding: .utf8)
let html = """
<!doctype html><style>body{margin:0;overflow:hidden}canvas{width:100vw;height:100vh}</style>
<canvas></canvas>
<script>
const report = text => window.webkit.messageHandlers.test.postMessage(String(text));
window.onerror = report;
window.onunhandledrejection = e => report(e.reason);
window.wallpaperRegisterAudioListener = fn => window.feed = fn;
</script>
<script type="module">
\(player)
const canvas = document.querySelector('canvas');
const layer = {
  kind:'shape',shape:'rectangle',x:320,y:180,width:120,height:120,rotation:0,
  id:'a',color:'#ff0000',opacity:100,blend:'source-over',audio:100,band:'bass',
  depth:150,bloom:0,light:0,water:0,keys:[],controls:['color','visible']
};
const doc = {width:640,height:360,duration:1000,fps:30,background:'#000000',layers:[layer]};
const check = async (x, expected, step) => {
  const until = performance.now() + 2500;
  let rgb;
  do {
    await new Promise(resolve => requestAnimationFrame(resolve));
    rgb = canvas.getContext('2d').getImageData(x * canvas.width / 640, canvas.height / 2, 1, 1).data;
    if (rgb.slice(0,3).join(',') === expected) return;
  } while (performance.now() < until);
  throw Error(step + ' received ' + rgb);
};
installPlayer(canvas,doc);
// Before the first animation frame, including a desktop started paused.
if (canvas.getContext('2d').getImageData(canvas.width/2,canvas.height/2,1,1).data[0] !== 255)
  throw Error('The first still required an animation frame');
await check(320,'255,0,0','initial');
window.wallpaperPropertyListener.applyUserProperties({tp_a_color:{value:'0 1 0'}});
await check(320,'0,255,0','property');
window.dispatchEvent(new MouseEvent('mousemove',{clientX:innerWidth,clientY:innerHeight/2}));
await check(320,'0,0,0','parallax');
await check(470,'0,255,0','parallax');
await check(540,'0,0,0','silent');
window.feed(Array(128).fill(1));
await check(540,'0,255,0','audio response');
window.__truongpaper_creator_update(doc,{tp_a_visible:false});
await check(470,'0,0,0','live update');
// Exercise the editor's image loader and cover crop with a generated PNG.
// The centre is green and the edges red. A square crop must omit both edges.
const photo = document.createElement('canvas');
photo.width = 64; photo.height = 16;
const fill = photo.getContext('2d');
fill.fillStyle = '#ff0000'; fill.fillRect(0,0,64,16);
fill.fillStyle = '#00ff00'; fill.fillRect(24,0,16,16);
const target = document.createElement('canvas');
target.width = target.height = 32;
const picture = {...layer,kind:'image',asset:'square.png',x:16,y:16,width:32,height:32,fit:'cover'};
const project = {...doc,width:32,height:32,layers:[picture]};
let painter;
await new Promise((resolve, reject) => {
  painter = createPainter(target, {resolve:()=>photo.toDataURL(), redraw:resolve, problem:reject, crossOrigin:true});
  painter.draw(project,0);
});
painter.draw(project,0);
for (const x of [3,16,28]) {
  const rgba = target.getContext('2d').getImageData(x,16,1,1).data;
  if (rgba[1] !== 255 || rgba[0] !== 0) throw Error('Image crop received ' + rgba);
}
painter.dispose();
report('WebKit Creator playback passed');
</script>
"""
view.loadHTMLString(html, baseURL: nil)
DispatchQueue.main.asyncAfter(deadline: .now() + 20) {
    print("WebKit failed to finish the Creator playback check")
    exit(1)
}
app.run()
