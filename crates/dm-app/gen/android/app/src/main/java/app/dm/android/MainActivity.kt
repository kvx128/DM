package app.dm.android

import android.content.Intent
import android.os.Bundle
import android.view.View
import android.webkit.WebView
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import org.json.JSONObject

class MainActivity : TauriActivity() {
  companion object {
    /** The activity while it is on the screen (DownloadService asks for leave to notify
     *  through it). Main thread only. */
    var shown: MainActivity? = null
      private set
  }

  private var webView: WebView? = null
  /** Text shared to dm (Share → dm in another app), until the page has taken it. */
  private var shared: String? = null

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    // Not again when the activity is only recreated (the screen turned, say).
    if (savedInstanceState == null) takeShared(intent)
    // Edge to edge (always, from Android 15) the page would run under the status bar, the
    // navigation bar and the keyboard: it is kept between them, and shrinks while the
    // keyboard is up, so a field being typed in stays in sight.
    val content = findViewById<View>(android.R.id.content)
    ViewCompat.setOnApplyWindowInsetsListener(content) { v, insets ->
      val bars = insets.getInsets(
        WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout() or WindowInsetsCompat.Type.ime()
      )
      v.setPadding(bars.left, bars.top, bars.right, bars.bottom)
      WindowInsetsCompat.CONSUMED
    }
  }

  override fun onResume() {
    super.onResume()
    shown = this
  }

  override fun onPause() {
    if (shown === this) shown = null
    super.onPause()
  }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    takeShared(intent)
  }

  override fun onWebViewCreate(webView: WebView) {
    this.webView = webView
    deliver()
  }

  private fun takeShared(intent: Intent?) {
    if (intent?.action != Intent.ACTION_SEND) return
    shared = intent.getStringExtra(Intent.EXTRA_TEXT)?.takeIf { it.isNotBlank() } ?: return
    deliver()
  }

  /** Hands the shared text to the page (window.dmShared in app.js), which treats it as a
   *  pasted link. It says "wait" until it is loaded and while a dialog is open, so
   *  nothing being typed is lost: then it is tried again every half second. */
  private fun deliver() {
    val text = shared ?: return
    val wv = webView ?: return
    wv.evaluateJavascript("window.dmShared ? dmShared(${JSONObject.quote(text)}) : 'wait'") { r ->
      if (shared != text) return@evaluateJavascript
      if (r == "\"wait\"") wv.postDelayed({ deliver() }, 500) else shared = null
    }
  }
}
