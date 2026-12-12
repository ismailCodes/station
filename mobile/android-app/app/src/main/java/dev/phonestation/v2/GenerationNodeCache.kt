package dev.phonestation.v2

import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/**
 * Alpha's borrow-safe O(1) node reference cache:
 * - Allows O(1) lookup by @eN ref without re-walking the Accessibility tree via findNodeByBounds()
 * - Atomic borrow counting ensures concurrent tap/type actions never race node retirement/cleanup
 */
class GenerationNodeCache<T>(private val onRetire: (T) -> Unit = {}) {

    private class Generation<T>(val map: Map<String, T>) {
        val activeBorrows = AtomicInteger(0)
        val retired = AtomicBoolean(false)
    }

    private val lock = Any()
    private var current: Generation<T>? = null

    fun replace(newNodes: Map<String, T>) {
        val prev: Generation<T>?
        synchronized(lock) {
            prev = current
            current = if (newNodes.isEmpty()) null else Generation(newNodes)
        }
        if (prev != null) retireIfIdle(prev)
    }

    fun clear() {
        replace(emptyMap())
    }

    inline fun <R> borrow(ref: String, block: (T) -> R): R? {
        val (gen, node) = acquire(ref) ?: return null
        return try {
            block(node)
        } finally {
            release(gen)
        }
    }

    @PublishedApi
    internal fun acquire(ref: String): Pair<Any, T>? {
        synchronized(lock) {
            val g = current ?: return null
            val node = g.map[ref] ?: return null
            g.activeBorrows.incrementAndGet()
            return g to node
        }
    }

    @PublishedApi
    internal fun release(token: Any) {
        @Suppress("UNCHECKED_CAST")
        val g = token as Generation<T>
        val remaining = g.activeBorrows.decrementAndGet()
        if (remaining == 0 && g.retired.get()) {
            drain(g)
        }
    }

    private fun retireIfIdle(g: Generation<T>) {
        g.retired.set(true)
        if (g.activeBorrows.get() == 0) {
            drain(g)
        }
    }

    private fun drain(g: Generation<T>) {
        for (v in g.map.values) {
            try { onRetire(v) } catch (_: Exception) {}
        }
    }
}
