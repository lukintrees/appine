#!/usr/bin/env python3
"""
Patches a Android dex file to replace a string in the string table.
Used to change the broadcast package name in termux-x11's CmdEntryPoint.class
so the ACTION_START broadcast reaches Appine instead of com.termux.x11.
"""
import struct
import sys

def parse_uleb128(data, offset):
    """Parse a uleb128-encoded integer starting at offset. Returns (value, new_offset)."""
    result = 0
    shift = 0
    while True:
        byte = data[offset]
        result |= (byte & 0x7F) << shift
        if byte & 0x80 == 0:
            break
        shift += 7
        offset += 1
    return result, offset + 1

def find_string_data_item(data, target_string):
    """Find the string_data_item offset for a given string in the dex."""
    # Dex header: 0x70 bytes
    # string_ids_size at 0x38, string_ids_off at 0x3C
    string_ids_size = struct.unpack('<I', data[0x38:0x3C])[0]
    string_ids_off = struct.unpack('<I', data[0x3C:0x40])[0]
    
    target_bytes = target_string.encode('utf-8')
    
    for i in range(string_ids_size):
        # Each string_id is 4 bytes (offset to string_data_item)
        string_data_off = struct.unpack('<I', data[string_ids_off + i*4 : string_ids_off + i*4 + 4])[0]
        
        # string_data_item: uleb128 length, then MUTF-8 bytes
        length, data_offset = parse_uleb128(data, string_data_off)
        string_bytes = data[data_offset:data_offset+length]
        
        if string_bytes == target_bytes:
            return string_data_off, length, data_offset
    
    return None, None, None

def patch_dex_string(data, old_string, new_string):
    """Patch the dex to replace old_string with new_string in the string table."""
    string_data_off, old_len, old_data_off = find_string_data_item(data, old_string)
    
    if string_data_off is None:
        raise ValueError(f"String '{old_string}' not found in dex")
    
    new_bytes = new_string.encode('utf-8')
    new_len = len(new_bytes)
    
    # Find space to store the new string. We'll append it at the end of the dex file.
    # The dex file ends at len(data). We'll append the new string_data_item there.
    new_string_data_off = len(data)
    
    # Build the new string_data_item: uleb128 length, then bytes
    new_item = bytearray()
    # Encode new_len as uleb128
    val = new_len
    while True:
        byte = val & 0x7F
        val >>= 7
        if val == 0:
            new_item.append(byte)
            break
        else:
            new_item.append(byte | 0x80)
    new_item.extend(new_bytes)
    
    # Append the new string_data_item to the dex
    data.extend(new_item)
    
    # Now patch the string_ids array entry to point to the new string_data_item.
    # We need to find which string_id index corresponds to old_string.
    string_ids_size = struct.unpack('<I', data[0x38:0x3C])[0]
    string_ids_off = struct.unpack('<I', data[0x3C:0x40])[0]
    
    for i in range(string_ids_size):
        current_off = struct.unpack('<I', data[string_ids_off + i*4 : string_ids_off + i*4 + 4])[0]
        if current_off == string_data_off:
            # Found the index, patch it to point to new_string_data_off
            struct.pack_into('<I', data, string_ids_off + i*4, new_string_data_off)
            break
    
    return data

def main():
    if len(sys.argv) < 4:
        print("Usage: patch_dex.py <input.dex> <old_string> <new_string> <output.dex>")
        sys.exit(1)
    
    input_path = sys.argv[1]
    old_string = sys.argv[2]
    new_string = sys.argv[3]
    output_path = sys.argv[4]
    
    with open(input_path, 'rb') as f:
        data = f.read()
    
    patched = patch_dex_string(data, old_string, new_string)
    
    with open(output_path, 'wb') as f:
        f.write(patched)
    
    print(f"Successfully patched dex: replaced '{old_string}' with '{new_string}'")

if __name__ == '__main__':
    main()