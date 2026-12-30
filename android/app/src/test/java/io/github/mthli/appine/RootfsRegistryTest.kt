package io.github.mthli.appine

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/** The registry record's serialization: what [Rootfs.stores] reads and [Rootfs.persist] writes. */
class RootfsRegistryTest {

    @Test
    fun parseStoresReadsDistroDirectoryPairs() {
        val list = Rootfs.parseStores("ALPINE:rootfs,DEBIAN:rootfs-debian,ARCH:rootfs-arch")
        assertEquals(
            listOf(
                Rootfs.Installed(Rootfs.Distro.ALPINE, "rootfs"),
                Rootfs.Installed(Rootfs.Distro.DEBIAN, "rootfs-debian"),
                Rootfs.Installed(Rootfs.Distro.ARCH, "rootfs-arch"),
            ),
            list,
        )
    }

    @Test
    fun parseStoresSkipsMalformedEntries() {
        // An unknown distro, a missing directory, an empty directory and a field-less entry are
        // skipped; the rest still load.
        val list = Rootfs.parseStores("NOPE:rootfs-nope,ALPINE:,DEBIAN:rootfs-debian,BROKEN")
        assertEquals(
            listOf(Rootfs.Installed(Rootfs.Distro.DEBIAN, "rootfs-debian")),
            list,
        )
    }

    @Test
    fun serializeStoresRoundTrips() {
        val list = listOf(
            Rootfs.Installed(Rootfs.Distro.ALPINE, "rootfs"),
            Rootfs.Installed(Rootfs.Distro.ARCH, "rootfs-arch"),
        )
        assertEquals("ALPINE:rootfs,ARCH:rootfs-arch", Rootfs.serializeStores(list))
        assertEquals(list, Rootfs.parseStores(Rootfs.serializeStores(list)))
    }

    @Test
    fun serializeStoresOfEmptyListIsEmpty() {
        assertEquals("", Rootfs.serializeStores(emptyList()))
        assertTrue(Rootfs.parseStores("").isEmpty())
    }

    @Test
    fun namedInstancesRoundTripAndKeepOldEntriesCompatible() {
        val list = listOf(
            Rootfs.Installed(Rootfs.Distro.ALPINE, "rootfs"),
            Rootfs.Installed(Rootfs.Distro.ALPINE, "rootfs-alpine-2", "Work, dev: 1"),
            Rootfs.Installed(Rootfs.Distro.DEBIAN, "rootfs-debian", "Debian test"),
        )
        val raw = Rootfs.serializeStores(list)
        assertEquals("ALPINE:rootfs,ALPINE:rootfs-alpine-2:Work%2C+dev%3A+1,DEBIAN:rootfs-debian:Debian+test", raw)
        assertEquals(list, Rootfs.parseStores(raw))
    }

    @Test
    fun oldTwoFieldEntriesGetTheDistroLabelAsName() {
        val list = Rootfs.parseStores("ALPINE:rootfs,DEBIAN:rootfs-debian")
        assertEquals(
            listOf(
                Rootfs.Installed(Rootfs.Distro.ALPINE, "rootfs", Rootfs.Distro.ALPINE.label),
                Rootfs.Installed(Rootfs.Distro.DEBIAN, "rootfs-debian", Rootfs.Distro.DEBIAN.label),
            ),
            list,
        )
    }
}
