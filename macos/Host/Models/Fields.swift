import Foundation

// every record of the status report is a flat bag of scalars, whether it arrives as a stream line or as JSON
typealias Fields = [String: String]

extension Dictionary where Key == String, Value == String {
    func text(_ key: String) -> String {
        self[key] ?? ""
    }

    func optionalText(_ key: String) -> String? {
        guard let value = self[key], !value.isEmpty else { return nil }
        return value
    }

    func number(_ key: String) -> UInt64 {
        guard let value = self[key] else { return 0 }
        if let parsed = UInt64(value) { return parsed }
        if let parsed = Double(value), parsed.isFinite, parsed > 0 { return UInt64(parsed) }
        return 0
    }

    func signed(_ key: String) -> Int64 {
        guard let value = self[key] else { return 0 }
        return Int64(value) ?? 0
    }

    func int(_ key: String) -> Int {
        Int(signed(key))
    }

    func flag(_ key: String) -> Bool {
        self[key] == "true"
    }
}

// conformers decode through FieldBag in their own init(from:); a protocol default could lose to the synthesized one
protocol FieldDecodable: Decodable {
    init(fields: Fields)
}

struct DynamicKey: CodingKey {
    let stringValue: String
    var intValue: Int? { nil }

    init?(stringValue: String) {
        self.stringValue = stringValue
    }

    init?(intValue: Int) {
        return nil
    }
}

struct ScalarText: Decodable {
    let text: String

    init(from decoder: Decoder) throws {
        let container = try decoder.singleValueContainer()
        if let value = try? container.decode(String.self) {
            text = value
        } else if let value = try? container.decode(Bool.self) {
            text = value ? "true" : "false"
        } else if let value = try? container.decode(Int64.self) {
            text = String(value)
        } else if let value = try? container.decode(UInt64.self) {
            text = String(value)
        } else if let value = try? container.decode(Double.self) {
            text = String(value)
        } else {
            throw DecodingError.dataCorruptedError(in: container, debugDescription: "not a scalar")
        }
    }
}

struct FieldBag: Decodable, Sendable {
    let fields: Fields

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: DynamicKey.self)
        var collected = Fields()
        for key in container.allKeys {
            if let scalar = try? container.decode(ScalarText.self, forKey: key) {
                collected[key.stringValue] = scalar.text
            }
        }
        fields = collected
    }
}

// one malformed element does not fail the whole list
struct Lossy<Value: Decodable>: Decodable {
    let value: Value?

    init(from decoder: Decoder) throws {
        value = try? Value(from: decoder)
    }
}

extension Lossy: Sendable where Value: Sendable {}

extension KeyedDecodingContainer {
    func lossyList<Element: Decodable>(_ type: Element.Type, forKey key: Key) -> [Element] {
        ((try? decode([Lossy<Element>].self, forKey: key)) ?? []).compactMap(\.value)
    }

    func text(_ key: Key) -> String {
        (try? decodeIfPresent(String.self, forKey: key)) ?? ""
    }

    func optionalText(_ key: Key) -> String? {
        guard let value = try? decodeIfPresent(String.self, forKey: key), !value.isEmpty else { return nil }
        return value
    }

    func number(_ key: Key) -> UInt64 {
        (try? decodeIfPresent(UInt64.self, forKey: key)) ?? 0
    }

    func flag(_ key: Key) -> Bool {
        (try? decodeIfPresent(Bool.self, forKey: key)) ?? false
    }
}
