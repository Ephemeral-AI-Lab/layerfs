// A single foreground bridge between a trusted mount controller and one folder view.
#include "channel.h"
#include <fcntl.h>
#include <io.h>
namespace {
using namespace bridge;

bool inputLine(std::string& out) {
    out.clear();
    while (out.size() <= 257) {
        int c = std::fgetc(stdin);
        if (c == '\n')
            return !out.empty();
        if (c < 32 || c > 126)
            return false;
        out.push_back(static_cast<char>(c));
    }
    return false;
}

bool initial(CatalogBuilder& listing) {
    std::string line;
    while (inputLine(line)) {
        if (line == ".")
            return true;
        if (line.size() < 3 || line[1] != ' ' || (line[0] != 'F' && line[0] != 'D'))
            return false;
        if (!listing.add(line[0] == 'D', wstring(line.begin() + 2, line.end())))
            return false;
    }
    return false;
}

bool snapshot(Channel& channel, const CatalogBuilder& listing, bool explorer) {
    uint64_t index = 0;
    for (const auto& row : listing.entries) {
        Frame data{1, row.folder ? Kind::Directory : Kind::File, ++index};
        if (!encode(data.from, row.text) || !channel.send(data))
            return false;
    }
    Frame ready{1, explorer ? Kind::Desktop : Kind::Ready, index};
    return channel.send(ready);
}

Kind renameOne(CatalogBuilder& list, const Frame& command) {
    wchar_t before[256]{}, after[256]{};
    if (!decode(command.from, before) || !decode(command.to, after) || !_wcsicmp(before, after))
        return Kind::Unknown;
    auto row = list.names.find(before);
    if (row == list.names.end() || *row != before)
        return Kind::Unknown;
    // Reserve the catalog change before publication. A stale target must never
    // silently replace an entry if the controller answers with an inconsistent ACK.
    auto [pending, inserted] = list.names.emplace(after);
    if (std::fprintf(stdout, "rename\n%s\n%s\n", command.from, command.to) < 0 ||
        std::fflush(stdout))
        return Kind::Unknown;
    std::string result;
    if (!inputLine(result))
        return Kind::Unknown;
    if (result == "exists") {
        if (inserted)
            list.names.erase(pending);
        return Kind::Occupied;
    }
    if (!inserted || result != "renamed")
        return Kind::Unknown;
    list.names.erase(row);
    return Kind::Renamed;
}
} // namespace

int serve(bool explorer) {
    auto input = GetStdHandle(STD_INPUT_HANDLE);
    auto output = GetStdHandle(STD_OUTPUT_HANDLE);
    if (GetFileType(input) != FILE_TYPE_PIPE || GetFileType(output) != FILE_TYPE_PIPE ||
        _setmode(_fileno(stdin), _O_BINARY) == -1 || _setmode(_fileno(stdout), _O_BINARY) == -1)
        return 64;
    Session self;
    if (!self.init())
        return 65;
    CatalogBuilder listing;
    if (!initial(listing))
        return 66;
    GUID nonce{};
    wchar_t id[39]{};
    if (FAILED(CoCreateGuid(&nonce)) || StringFromGUID2(nonce, id, 39) != 39 || !validId(id))
        return 67;
    Channel channel;
    if (!channel.listen(id, self, input))
        return 68;
    if (std::fprintf(stdout, "ready %ls\n", id) < 0 || std::fflush(stdout))
        return 69;
    if (!channel.accept(self) || (explorer && !channel.desktopPeer()))
        return 70;
    if (!snapshot(channel, listing, explorer))
        return 71;
    listing.entries.clear();
    if (explorer) {
        Frame proof{};
        if (!channel.receive(proof, 6000) || proof.kind != Kind::Activated || proof.serial ||
            !blank(proof.from) || !blank(proof.to) || !channel.desktopPeer() ||
            std::fputs("activated\n", stdout) == EOF || std::fflush(stdout))
            return 77;
    }
    uint64_t serial = 0;
    for (;;) {
        Frame request{};
        if (!channel.receive(request, INFINITE) || (explorer && !channel.desktopPeer()))
            return 72;
        if (request.kind == Kind::Close && request.serial == serial && blank(request.from) &&
            blank(request.to))
            return 0;
        if (request.kind != Kind::Rename || serial == UINT64_MAX || request.serial != ++serial)
            return 73;
        auto result = renameOne(listing, request);
        Frame reply{1, result, serial};
        if (!channel.send(reply))
            return 74;
        if (result == Kind::Unknown)
            return 75;
    }
}
