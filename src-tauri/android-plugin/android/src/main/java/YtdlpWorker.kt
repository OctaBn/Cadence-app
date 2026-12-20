package dev.cadence.android

import android.content.Context
import android.os.Build
import android.util.Log
import app.tauri.plugin.JSObject
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.IOException
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException
import java.util.concurrent.atomic.AtomicLong

/**
 * Keeps one Python with yt-dlp loaded (src-tauri/src/ytdlp/worker.py), so a
 * song's lookup doesn't pay for starting Python and loading yt-dlp, a second
 * or more on a phone. It runs the copy youtubedl-android unpacked, set up the
 * way the library sets up its own runs (`YoutubeDL.executeImpl`). If it
 * can't start, the caller runs yt-dlp the library's way.
 */
internal object YtdlpWorker {
    private const val TAG = "CadenceYtdlp"

    /** One running Python and the runs it hasn't answered yet. */
    private class Worker(val process: Process) {
        val input = process.outputStream.bufferedWriter()
        val waiting = ConcurrentHashMap<Long, CompletableFuture<JSObject?>>()
    }

    private var worker: Worker? = null
    private val ids = AtomicLong()

    /** yt-dlp's exit code and output for `args`, or null if the worker couldn't run them. */
    fun run(context: Context, script: String, args: List<String>): JSObject? {
        for (attempt in 0..1) {
            val id = ids.incrementAndGet()
            val reply = CompletableFuture<JSObject?>()
            var reused = false
            var writeFailed = false
            val running = synchronized(this) {
                reused = worker != null
                val w = worker ?: start(context, script) ?: return null
                w.waiting[id] = reply
                try {
                    w.input.write(JSONObject().put("id", id).put("args", JSONArray(withRuntime(context, args))).toString())
                    w.input.newLine()
                    w.input.flush()
                    w
                } catch (e: IOException) {
                    w.waiting.remove(id)
                    stopWorker(w)
                    writeFailed = true
                    null
                }
            }
            if (running == null) {
                if (writeFailed && reused && attempt == 0) continue
                return null
            }
            val result = try {
                // Playlist imports can take a while; a worker that hangs longer is given up on.
                reply.get(5, TimeUnit.MINUTES)
            } catch (_: TimeoutException) {
                // Don't rerun a hung request via the library, which has no timeout.
                running.waiting.remove(id)
                stopWorker(running)
                return failure("the bundled yt-dlp timed out")
            } catch (e: Exception) {
                running.waiting.remove(id)
                stopWorker(running)
                return null
            }
            if (result != null) return result
            // If an idle worker exited right as we sent the request, restart once.
            if (!reused || attempt > 0) return null
        }
        return null
    }

    /** Ends a broken worker so the next request can start a new one. */
    @Synchronized
    fun stop() = stopWorker(null)

    @Synchronized
    private fun stopWorker(target: Worker?) {
        val w = target ?: worker ?: return
        if (worker === w) worker = null
        kill(w.process)
        for (id in w.waiting.keys.toList()) w.waiting.remove(id)?.complete(null)
    }

    private fun kill(process: Process) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) process.destroyForcibly() else process.destroy()
    }

    private fun waitFor(process: Process, minutes: Long): Boolean {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) return process.waitFor(minutes, TimeUnit.MINUTES)
        val done = CompletableFuture<Int>()
        Thread({
            try {
                done.complete(process.waitFor())
            } catch (_: InterruptedException) {
                done.complete(-1)
            }
        }, "ytdlp-once-wait").start()
        return try {
            done.get(minutes, TimeUnit.MINUTES)
            true
        } catch (_: Exception) {
            false
        }
    }

    private fun failure(message: String): JSObject =
        JSObject().put("exitCode", 1).put("out", "").put("err", "ERROR: $message")

    /** The options the library adds to each of its runs. */
    private fun withRuntime(context: Context, args: List<String>): List<String> {
        val lib = context.applicationInfo.nativeLibraryDir
        val extra = mutableListOf("--js-runtimes", "quickjs:$lib/libqjs.so", "--ffmpeg-location", "$lib/libffmpeg.so")
        if ("--cache-dir" !in args) extra += "--no-cache-dir"
        return extra + args
    }

    /**
     * Runs the yt-dlp zip at [archive] (the official copy) once, in a Python of
     * its own, so its modules never mix with the worker's. Gives up after five
     * minutes, like the worker.
     */
    fun runOnce(context: Context, archive: String, args: List<String>): JSObject {
        val process = try {
            python(context, listOf(archive) + withRuntime(context, args)).start()
        } catch (e: IOException) {
            return failure("Python didn't start: ${e.message}")
        }
        process.outputStream.close()
        // A thread each: one read waiting on the other could leave a pipe full.
        val out = readAll(process.inputStream, "ytdlp-once-out")
        val err = readAll(process.errorStream, "ytdlp-once-err")
        if (!waitFor(process, 5)) {
            kill(process)
            return failure("the official yt-dlp timed out")
        }
        // Which copy answered, for the log; never the URLs it printed.
        Log.i(TAG, "official yt-dlp ${File(archive).name} exited with ${process.exitValue()}")
        // Never report a failed read as a successful --version with empty output.
        return try {
            CompletableFuture.allOf(out, err).get(10, TimeUnit.SECONDS)
            JSObject().put("exitCode", process.exitValue()).put("out", out.get()).put("err", err.get())
        } catch (_: TimeoutException) {
            failure("reading official yt-dlp output timed out")
        } catch (_: Exception) {
            failure("couldn't read official yt-dlp output")
        }
    }

    private fun readAll(stream: java.io.InputStream, name: String): CompletableFuture<String> {
        val text = CompletableFuture<String>()
        Thread({
            try {
                text.complete(stream.bufferedReader().readText())
            } catch (e: IOException) {
                text.completeExceptionally(e)
            }
        }, name).start()
        return text
    }

    /** Python set up the way the library sets up its own runs, to run [args]. */
    private fun python(context: Context, args: List<String>): ProcessBuilder {
        val lib = context.applicationInfo.nativeLibraryDir
        val packages = File(context.noBackupFilesDir, "youtubedl-android/packages")
        val python = File(packages, "python")
        return ProcessBuilder(listOf("$lib/libpython.so") + args).apply {
            environment().apply {
                put("LD_LIBRARY_PATH", "$python/usr/lib:$packages/ffmpeg/usr/lib:$packages/aria2c/usr/lib")
                put("SSL_CERT_FILE", "$python/usr/etc/tls/cert.pem")
                put("PATH", System.getenv("PATH")?.takeIf { it.isNotBlank() }?.let { "$it:$lib" } ?: lib)
                put("PYTHONHOME", "$python/usr")
                put("HOME", "$python/usr")
                put("TMPDIR", context.cacheDir.absolutePath)
            }
        }
    }

    private fun start(context: Context, script: String): Worker? {
        val ytdlp = File(context.noBackupFilesDir, "youtubedl-android/yt-dlp/yt-dlp")
        if (!ytdlp.exists() || !File(script).exists()) return null
        val process = try {
            python(context, listOf(script, ytdlp.absolutePath)).start()
        } catch (e: IOException) {
            Log.w(TAG, "worker didn't start", e)
            return null
        }
        val w = Worker(process)
        worker = w
        Thread({ readReplies(w) }, "ytdlp-worker").start()
        // Python's own messages; reading them keeps the pipe from filling up.
        Thread({
            try {
                process.errorStream.bufferedReader().forEachLine { Log.d(TAG, it) }
            } catch (e: IOException) {
                // Stopping the worker can close this pipe mid-read.
            }
        }, "ytdlp-worker-err").start()
        return w
    }

    private fun readReplies(w: Worker) {
        try {
            w.process.inputStream.bufferedReader().forEachLine { line ->
                val msg = try {
                    JSONObject(line)
                } catch (e: Exception) {
                    return@forEachLine
                }
                w.waiting.remove(msg.optLong("id"))?.complete(
                    JSObject()
                        .put("exitCode", msg.optInt("code", 1))
                        .put("out", msg.optString("out"))
                        .put("err", msg.optString("err")),
                )
            }
        } catch (e: IOException) {
            // It was stopped.
        }
        // It quit (idle, or it failed): what it still had runs the library's way.
        synchronized(this) {
            if (worker === w) worker = null
        }
        for (id in w.waiting.keys.toList()) w.waiting.remove(id)?.complete(null)
    }
}
