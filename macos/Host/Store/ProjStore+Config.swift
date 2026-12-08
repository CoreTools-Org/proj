import Foundation

extension ProjStore {
    func refreshConfig() async {
        guard let client else { return }
        config.begin()
        do {
            config.succeed(try await client.configList())
            if configPath == nil { configPath = try? await client.configPath() }
        } catch {
            config.fail(error.localizedDescription)
        }
    }

    func entry(for key: String) -> ConfigEntry? {
        config.value?.first { $0.key == key }
    }

    func setConfig(_ key: String, to value: String) async {
        guard let client else { return }
        pendingKeys.insert(key)
        defer { pendingKeys.remove(key) }
        do {
            try await client.configSet(key, value)
            configErrors[key] = nil
        } catch {
            configErrors[key] = error.localizedDescription
        }
        await refreshConfig()
    }

    func resetConfig(_ key: String) async {
        guard let client else { return }
        pendingKeys.insert(key)
        defer { pendingKeys.remove(key) }
        do {
            try await client.configUnset(key)
            configErrors[key] = nil
        } catch {
            configErrors[key] = error.localizedDescription
        }
        await refreshConfig()
    }
}
